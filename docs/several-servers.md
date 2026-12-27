# Several search servers

How to keep answering searches when a server stops. It depends on where the documents come from:

- **From PostgreSQL, MySQL or MariaDB:** each server [follows the database](#each-server-follows-the-database) by itself.
- **Your app writes them to TalonSearch:** one server, the leader, takes the writes, and the others [keep copies](#copies-of-a-server-that-your-app-writes-to).

## Copies of a server that your app writes to

A copy fetches the leader's indexes to its own disk, follows every write, and answers searches by itself. It goes on when the leader stops, and also when it starts again without the leader. It takes no writes: when the leader is gone, they fail until it is back.

1. Make a secret of 16 characters or more, and put it in the environment of each server, for example as `CLUSTER_SECRET`.
2. Give the leader a `cluster` setting in its [`talonsearch.json`](config.md), an address that the other servers can reach, and start it with `talonsearch serve`:

   ```json
   {
     "http": "10.0.0.1:7700",
     "cluster": { "secret": "$CLUSTER_SECRET" },
     "indexes": { "products": {} }
   }
   ```

3. On each other server, also name the leader. It needs no `indexes`:

   ```json
   {
     "http": "10.0.0.2:7700",
     "cluster": { "secret": "$CLUSTER_SECRET", "leader": "http://10.0.0.1:7700" }
   }
   ```

4. Ask the copy how it is doing with `curl http://10.0.0.2:7700/health`:

   ```json
   {
     "ok": true,
     "version": "0.1.0",
     "indexes": ["products"],
     "role": "copy",
     "leader": "http://10.0.0.1:7700",
     "copies": [{ "index": "products", "behind_seconds": 0.412 }]
   }
   ```

`talonsearchd` does the same with `--leader http://10.0.0.1:7700` and the secret in `TALONSEARCH_CLUSTER_SECRET`. The leader needs only the secret.

**Keep the servers on a private network.** The secret and the documents travel without encryption, and searches need no login. Between two sites, use a tunnel such as WireGuard.

**Send searches to any server and writes to the leader.** A copy answers a write with status `403`, the code `read_only` and the address of the leader in `leader`. Until its first copy of an index is whole, it answers searches of it with `503` and the code `index_copying`.

**How far behind a copy is:** `behind_seconds` says that the copy has every write that the leader had taken that long ago. Up to a second is normal when nothing is written, because the leader then answers once a second. It is `null` when the copy has not reached the leader since it started, and it grows when the leader is gone; `problem` then says why. A load balancer can leave out a copy that is too far behind. [`GET /metrics`](slow-searches.md) has the same as `talonsearch_copy_behind_seconds`.

**When a copy cannot find out which indexes the leader has,** for example with a wrong secret, `/health` says why in a `problem` of its own, beside `leader`. `ok` is false then as long as the copy has no index to search. With one, it goes on answering, and `ok` stays true.

**What is copied:** every index of the leader with its settings, also one that is created later. An index in the `indexes` of a copy must have the settings of the leader's, or it is not copied and `problem` names the difference. The leader reads its `source`; a copy ignores it.

**What is not copied:** more than 1,000 indexes, and on Windows and macOS a second index whose name differs only in upper and lower case, or on Windows one named like a device, such as `aux`. `problem` or the log of the copy says so.

**How many copies a leader can have:** its copies together have 1,024 connections, one for each index of each copy and one more for each copy. That is 100 indexes on ten copies, or 300 on three. An index that finds no room says so in `problem`, and tries again. One index can have 256 copies at most, and one that has stopped counts for two more minutes.

**An index with the same name that is already on a copy is replaced** by the leader's. One that the leader deletes stays on the copies, because a leader that has lost its disk looks the same. To delete it there too, stop the copy and delete its folder in `data_dir`.

**When a copy is slow or gone,** the leader does not wait for it. It keeps files that a copy is still fetching for two minutes after the last request, and no more than 1 GiB or the size of the index.

**When the disk of a copy is full,** it goes on with the documents it had, says so in `problem`, and tries again. While it takes a new state, it needs space for the old files and the new ones.

**After a power cut,** a copy can lack the last moments that it had already shown, as the leader can. It answers with what it has, and gets the rest again from the leader.

**When you restore an older backup on the leader,** its copies go back to it too. They always become what the leader is.

**Updates:** install the same version on all servers, the leader first, then one copy after another.

- When the new version has another index format, the leader [builds its indexes again](backups.md#moving-to-a-new-version) first. The copies answer with what they have meanwhile, and say in `problem` that they need the new version too.
- A copy never builds an index again itself. With the new version, it answers with the code `index_outdated` for an index of the old format until the leader's new one has arrived. So the other copies should still answer then, and a copy that is updated before the leader answers nothing for that long.
- When a copy with indexes of the old format becomes the leader, it builds them again like any other server.

**If the leader is lost for good,** stop a copy, remove `leader` from its `cluster` setting, list the indexes in `indexes`, and start it: it has all that it had received, and takes writes. Do not start the old leader again as a leader: two would take different writes. Give it the `leader` setting, and it becomes a copy.

On Windows, a copy cannot take over new settings of an index while it runs: stop it, delete the folder of the index, and start it again.

## Each server follows the database

Run `talonsearch serve` on each server, following the same database, and put a load balancer in front. Each keeps a full copy, so the others go on answering when one stops. They can differ for the moment a change takes to arrive. With a table on PostgreSQL, give each server its own `slot`; a `query` or `every` source needs nothing extra.

### When the database fails over

Point `url` at an address that always leads to the primary, such as a local HAProxy. `serve` waits until a primary answers, then checks whether its saved position still means something there. If it does, `serve` continues where it was. If not, it reads the tables again and keeps answering meanwhile. It also does that when the failover lost changes the index already had, so results match the database again.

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
