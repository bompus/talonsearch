# Several search servers

Run `talonsearch serve` on each server, following the same database, and put a load balancer in front. Each keeps a full copy, so the others go on answering when one stops. They can differ for the moment a change takes to arrive. With a table on PostgreSQL, give each server its own `slot`; a `query` or `every` source needs nothing extra.

**When the database fails over:** point `url` at an address that always leads to the primary, such as a local HAProxy. `serve` waits until a primary answers, then checks whether its saved position still means something there. If it does, `serve` continues where it was. If not, it reads the tables again and keeps answering meanwhile. It also does that when the failover lost changes the index already had, so results match the database again.

To continue without reading the tables again, PostgreSQL 17 or later must copy the slots to its standbys. `serve` already marks its slots for that. The servers need:

| Setting                                 | Where                                                                                                                        |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `wal_level = logical`                   | Every server                                                                                                                 |
| `sync_replication_slots = on`           | Standbys                                                                                                                     |
| `hot_standby_feedback = on`             | Standbys                                                                                                                     |
| `primary_slot_name`                     | Standbys. Patroni sets it when `use_slots` is on                                                                             |
| `dbname` in `primary_conninfo`          | Standbys                                                                                                                     |
| `synchronized_standby_slots` (optional) | Primary: never send a change to search servers before the standbys have it. A listed standby that is down stops live updates |

Check it on a standby: `SELECT slot_name, synced, temporary FROM pg_replication_slots` should show each slot with `synced` true and `temporary` false. After a failover, the old primary comes back with its own copy of the slots, which blocks copying until they are dropped there. Patroni 4.1 leaves that to you:

```sql
SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots
WHERE pg_is_in_recovery() AND slot_type = 'logical' AND failover AND NOT synced AND NOT active;
```

MySQL and MariaDB give each server its own change log positions, so `serve` always reads the tables again after a failover there.

## Taking the load off the primary

From PostgreSQL 16 on, `url` can be the address of a standby. `serve` then reads the tables and follows the changes there, and never connects to the primary. It needs:

- `wal_level = logical` on both servers, and `hot_standby_feedback = on` on the standby. Without the second one, the primary can remove what the slot still needs, and the tables are read again.
- A publication, made on the primary by the owner of the tables: `CREATE PUBLICATION talonsearch FOR TABLE products`. When one is missing or not right, `serve` ends and says which statement to run there.
- The same rights as on a primary. The slot is made on the standby, with `_standby` after its name.

**The first start can take a while:** a new slot on a standby waits for a snapshot that the primary writes every 15 seconds, and only when something has changed. `SELECT pg_log_standby_snapshot()` on the primary, once or a few times, ends the wait.

**One address is one server.** A proxy may lead to another server when the first one is gone, but must not spread connections over several standbys: `serve` follows the slot of one, and would start again each time. A list of hosts and `target_session_attrs` are refused.

**When the standby takes over, or the address leads elsewhere,** the rules are those from above: `serve` continues where the new server has its slot and all that the index has, and otherwise reads the tables again while it keeps answering. After a failover amid changes, expect it to read them again. When that server fails over in turn, the tables are read again too, as PostgreSQL copies no slot that was made on a standby. When the address of a primary leads to a standby, `serve` first waits a minute for that one to take over.

**A slot stays behind** on a server that the address no longer leads to, and has that server keep its change log until the disk is full. Drop it there, or set a limit with `max_slot_wal_keep_size`:

```sql
SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots
WHERE slot_name LIKE 'talonsearch%' AND NOT active;
```
