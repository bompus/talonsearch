# Backing up and restoring

```bash
talonsearch backup /backups --keep 48          # every index in the config, or name some
talonsearch list-backups /backups              # what is there
talonsearch restore products /backups          # the newest; add --at 2026-12-22T17:00 for an older one
```

- **`backup` works while the index is being served.** It saves one moment, and writes and searches go on. Run it from cron or a systemd timer as often as you like: most files of an index never change, and those are stored once. If one index cannot be saved, the others still are, and the exit code is 1.
- **Files are compressed** with zstd, except those that it makes less than a tenth smaller. 10,000,000 generated documents take 1.2 GiB instead of 1.7, and 297,587 real texts 186 MiB instead of 198, as the texts are compressed in the index already. The first backup of the larger one takes about 5 seconds and 7 of processor time, and one after a few writes less than 0.1. `backup` compresses on a quarter of the processor's threads, but at most four, and reads on one more; the rest stay free for searches. `zstd -d` reads the files too.
- **Three sizes.** `bytes` is the size of the index, which `restore` needs on the disk. `stored_bytes` is what the files of that backup take in the directory, with those that other backups share. `new_bytes` is what this run of `backup` added.
- **Every backup has all it needs.** `--keep 48` deletes those older than the newest 48 of each index, and then the files that none of the others has. It never deletes a file it did not write, and `backup` refuses a directory with other files in it. Backups of an index without documents do not count, and `--keep` deletes nothing when one is made, so a server that lost its disk and started again with an empty index does not push out the good ones. In that case, `restore` needs `--at` with the time of a good one, as the newest is empty. `--keep` cannot tell when an index is only partly filled again.
- **Damage is found.** `backup` saves no segment file that has changed since it was written: the error names it and says what to do, and the earlier backups stay. About once a day, `backup` reads again the stored files that the index still has, and replaces those that have changed. `restore` checks every file against the SHA-256 it had in the index.
- **`restore` leaves the index alone until the copy is whole** and opens. An existing index is only replaced with `--force`. If it is stopped while it puts the copy in place, the next `talonsearch` command that uses the index puts the old one back, and until then no program can create a new one there. Stop `serve` first: the index must not be open for writing. When `serve` starts again, an index that follows a table reads it again to catch up. Until the database can be reached, it answers from the restored copy, if that copy ever held the whole table. On Linux and macOS, a program that has it open for reading keeps the old files until it opens the index again. Close such programs first on Windows, which does not replace a folder with open files. On Linux and macOS only the user that runs `restore` can read the new index, whatever the access rights of the one before. The config must have the settings the index had, such as `language`.
- **Keep the directory on another machine or disk.** It can be a network mount, or a copy made with a tool such as `rclone` or `rsync`. Make such a copy while no `backup` runs. The files hold your documents and are not encrypted. On Linux and macOS only the user that runs `backup` can read them; on Windows they get the rights of the directory you choose.

To keep a copy in an S3 bucket or another cloud storage, set up a remote in [rclone](https://rclone.org) and run this script from cron or a timer:

```bash
set -e
talonsearch backup /backups --keep 48
rclone copy /backups/files remote:my-bucket/search/files       # new files first,
rclone sync /backups/indexes remote:my-bucket/search/indexes   # then the lists that name them,
rclone sync /backups/files remote:my-bucket/search/files       # and last, delete what no list names
```

In this order, a run that is stopped halfway leaves no backup in the bucket without its files, and the next run finishes it. To restore, copy it back with `rclone copy remote:my-bucket/search /restored` and run `talonsearch restore products /restored`.

An interrupted backup is not listed, and the next run continues with what it had copied. Times are in UTC. A later version of TalonSearch can read these backups; an earlier one refuses those it does not know.

## Moving to a new version

Make a backup first, with the version that you have: an earlier version cannot open an index any more that a later one has written to. Then install the new version and start it.

Most versions open the indexes of the one before. When one divides texts into words in another way, `talonsearch serve` and `talonsearchd` build those indexes again when they start, from the texts that are in them, and say so on stderr. Until an index is done, searches of it get `503` with the code `index_upgrading`, and `GET /health` lists it under `upgrading`. The other indexes answer meanwhile.

|                     | 1,000,000 short texts | 292,404 forum posts | 1,000,000 longer texts |
| ------------------- | --------------------- | ------------------- | ---------------------- |
| Size of the index   | 181 MB                | 209 MB              | 1.4 GB                 |
| Time, on 24 threads | 1.6 seconds           | 1.4 to 3.3 seconds  | 20 seconds             |
| Memory              | 0.5 GB                | 0.6 GB              | 1.5 GB                 |

- **To do it yourself,** before you start the server or without one, run `talonsearch upgrade` for all indexes in `talonsearch.json`, or name some of them. It also takes the folder of an index that only your program uses.
- **Disk:** the old index stays until the new one is whole. There has to be room for a second one, a quarter more and 64 MB. When there is not, it says how much is missing before it begins.
- **When it is stopped,** by a power cut, a full disk or you, the old index is as it was. The next start does it again.
- **When a text, an ID or the checksums are damaged,** the old index stays, and the message names each document or file. A damaged file that only searches need is named too, but does not stop it, as it is made again from the texts. Restore a backup. An index with a `source` is made anew with `talonsearch sync --rebuild <index>`; until then, `serve` does not start.
- **An index with a `source`** goes on with the changes since the last one it had. Its tables are not read again.
- **In your own program,** `open` fails and names the function that does it: `TalonNativeIndex.upgrade(dir)` in place of `open(dir)`, `UpgradeNative` in Go and `TalonEngine::upgrade` in Rust. It opens the index too, except in Rust.
- **Programs that only read,** such as `talonsearchd --read-only-live`, never do it. That server lists the index under `outdated` in `/health` and opens it once the program that writes it has built it again.

`backup` refuses an index of an earlier version until it is built again. `restore` builds a backup that an earlier version made again by itself.

### When the format has changed

An index from before one list, [`fields`](fields.md), said what each field is cannot be built again. This version does not open it and says that it was made before the format changed. Nothing in it is touched. To move it:

1. Write its documents to a file, with the version that made it: `talonsearch export products products.jsonl.zst`. An index with a `source` needs no file.
2. Install the new version, and write the settings in `talonsearch.json` in the new form. A setting that is gone is an error, which says how to write it now.
3. Move the folder of the old index out of `data_dir`, and make a new one from the file: `talonsearch import products products.jsonl.zst`. An index with a `source` is made from its tables, and needs nothing to be moved: `talonsearch sync --rebuild products`.

A program that opens the index itself gets the same error. It moves in the same way, as `export` also takes the folder of an index. A table in SQLite can only be dropped by the version that made it, so run `DROP TABLE` before you install the new one. Then make it with `CREATE VIRTUAL TABLE` in another folder, and fill it from your own table. A backup of such an index can only be restored by the version that made it.
