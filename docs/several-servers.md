# Several search servers

Run `talonsearch serve` on each server, following the same database, and put a load balancer in front. Each keeps a full copy, so the others go on answering when one stops. They can differ for the moment a change takes to arrive. With a table on PostgreSQL, give each server its own `slot`; a `query` or `every` source needs nothing extra.

**When the database fails over:** point `url` at an address that always leads to the primary, such as a local HAProxy, or name all PostgreSQL servers in it ([below](#several-postgresql-servers-in-one-address)). `serve` waits until a primary answers, then checks whether its saved position still means something there. If it does, `serve` continues where it was. If not, it reads the tables again and keeps answering meanwhile. It also does that when the failover lost changes the index already had, so results match the database again.

To continue without reading the tables again, PostgreSQL 17 or later must copy the slots to its standbys. `serve` already marks its slots for that. The servers need:

| Setting                                 | Where                                                                                                                        |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `wal_level = logical`                   | Every server                                                                                                                 |
| `sync_replication_slots = on`           | Standbys                                                                                                                     |
| `hot_standby_feedback = on`             | Standbys                                                                                                                     |
| `primary_slot_name`                     | Standbys. Patroni sets it when `use_slots` is on                                                                             |
| `dbname` in `primary_conninfo`          | Standbys                                                                                                                     |
| `synchronized_standby_slots` (optional) | Primary: never send a change to search servers before the standbys have it. A listed standby that is down stops live updates |

Check it on a standby: `SELECT slot_name, synced, temporary FROM pg_replication_slots` should show each slot with `synced` true and `temporary` false. After a failover, the old primary comes back with its own copy of the slots, which blocks copying until they are dropped there. `serve` drops its own there when its `url` names several servers, and this one among them. Patroni 4.1 leaves the others to you:

```sql
SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots
WHERE pg_is_in_recovery() AND slot_type = 'logical' AND failover AND NOT synced AND NOT active;
```

MySQL and MariaDB give each server its own change log positions, so `serve` always reads the tables again after a failover there. A replica of them can be followed like any server, if it has `log_slave_updates = ON`.

## Several PostgreSQL servers in one address

```json
"url": "postgres://search:secret@db1,db2:5433/shop?target_session_attrs=prefer-standby"
```

This is the form that `psql` takes too. The password and the database are the same for all.

| `target_session_attrs` | What `serve` follows                                                                          |
| ---------------------- | --------------------------------------------------------------------------------------------- |
| left out, or `primary` | The primary. After a failover it finds the new one by itself, and keeps away from the old one |
| `prefer-standby`       | A standby, so that the primary does not have the work. The primary while no standby answers   |
| `standby`              | Only a standby                                                                                |
| `any`                  | The first that answers, or one where it can go on without reading the tables again            |

Following a standby needs PostgreSQL 16 or later, and a few things:

- **On the primary:** `wal_level = logical`. The publication is made there too: `serve` does that when the `url` names the primary, and otherwise says which statement to run.
- **On the standby:** `hot_standby_feedback = on` and a `primary_slot_name`. Otherwise the primary may delete what the slot on the standby needs, and `serve` reads the tables again.
- **The first start** can take up to a minute when the `url` does not name the primary, because a slot on a standby waits for snapshots that the primary writes every 15 seconds.

**Going from one server to another** costs no reading when both are there: `serve` makes a slot on the other server, goes on here until its position is past where that slot begins, and then goes on there. With `prefer-standby` it looks twice a minute for a standby that is back. A standby that becomes the primary while it is followed just goes on. Only when the followed server is lost and no other has a slot does `serve` read the tables again, and it answers from its last copy meanwhile.

**When an old primary goes on** after its standby took over, and somebody still writes to it, `serve` leaves it within a minute, also when the connection to it is still open. If the index already had changes that only the old one has, `serve` reads the tables again from the new one. This also holds for one address that then leads to the new primary. `serve` tells the two apart by their timeline, so it cannot when two standbys were both made the primary.

**Slots:** with several servers or `target_session_attrs`, the name of a slot is that of `slot`, a number of the data directory, and `_standby` on a standby, such as `talonsearch_shop_5f0c12ab_standby`. `serve` drops a slot that it no longer uses, as it would make that server keep changes for ever. It drops only slots with its own number, which it wrote down before it made them, and none that is active. A copy of a data directory gets a number and slots of its own, and reads the tables once. When you stop using `serve`, or go from one server in the `url` to several, drop the slot that is left yourself.

An index is as old as the standby that it follows. When the standby no longer gets changes from its primary, `serve` cannot tell that from a quiet time, so watch the replication itself.
