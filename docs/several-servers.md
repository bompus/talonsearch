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
