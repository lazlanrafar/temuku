# A second copy of the backups in a bucket

GitHub holds the first copy of every backup, and the hub may delete it there: that is how old days go. Whoever takes over the hub or the GitHub account could delete all of them. A bucket with a lock keeps a second copy that neither can delete. This guide sets one up on Cloudflare R2. Any other S3 service works when it answers on `https://HOST` without a port and takes `PUT` with AWS Signature Version 4.

What goes there is the same encrypted files as on GitHub, each as `TAG/ASSET`, for example `backup/KEY8/PROJECT-SERVICE-ID/2026-12-30/shop.dump.age`. How the backups work is in [Deployer](../architecture/deployer.md#backups).

## Set it up

1. In the Cloudflare dashboard open **R2 object storage** and create a bucket, for example `temuku-backups`. Keep it private: no public address and no custom domain. A bucket for nothing else is best, because the lock and the lifecycle rule below hold for all of it.
2. Open **Settings** of the bucket. Under **Bucket lock rules** add a rule with an empty prefix and a retention of **14 days**. No one can delete or replace a file before that, not even with the token of the hub.
3. Under **Object lifecycle rules** add a rule with an empty prefix that deletes objects **30 days** after they were uploaded. The hub never deletes anything here, so without this rule the bucket only grows. The rule has to be longer than the lock.
4. In the R2 overview open **Manage API tokens** and create a token with the permission **Object Read & Write** for **this bucket only**. A token with an admin permission could take the lock away, so do not use one. Copy the access key ID and the secret access key: Cloudflare shows them once.
5. In Temuku open **Hub settings > Backups** and fill in:
   - **Endpoint**: `https://ACCOUNT.r2.cloudflarestorage.com`, without the name of the bucket. A bucket in a jurisdiction has its own, such as `https://ACCOUNT.eu.r2.cloudflarestorage.com`.
   - **Region**: `auto`.
   - the name of the bucket and both keys.

Saving writes a small file below `temuku-test/`. When the bucket refuses it nothing is saved, and the message says why. Each save writes a new one, because the one before is locked. The lifecycle rule deletes them.

With Wrangler, steps 1 to 3 are:

```sh
npx wrangler r2 bucket create temuku-backups
npx wrangler r2 bucket lock add temuku-backups --name keep-14-days --retention-days 14
npx wrangler r2 bucket lifecycle add temuku-backups delete-after-30-days --expire-days 30
```

Update the deployer on every server to 1.5.0 or later. An older one makes no copy, and its backups say so.

Do not keep the Cloudflare login on the hub. The lock protects from the hub, not from somebody who can sign in to Cloudflare, so use two-step login there.

## When a copy fails

- A failed copy never fails the backup. The run shows it at the file, and the settings show the last reason.
- When the copies of a service fail for a whole day, its `backup` alert opens.
- When GitHub is away the files still go to the bucket. The run counts as failed and is tried again after an hour (volumes at their next time), each time with new files in the bucket. Repair GitHub soon, or the bucket grows faster.
- Nothing in the bucket is replaced. Another backup of the same day gets the time in its name, such as `shop.090000.dump.age`.

## Restore from the bucket by hand

You need [age](https://github.com/FiloSottile/age) and the private key from **Hub settings > Backups**. Download it before you need it: the hub's own copy is lost together with the hub.

1. Download the file in the Cloudflare dashboard, or with any S3 client:

   ```sh
   export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_DEFAULT_REGION=auto
   export AWS_ENDPOINT_URL=https://ACCOUNT.r2.cloudflarestorage.com
   aws s3 ls --recursive s3://temuku-backups/backup/
   aws s3 cp s3://temuku-backups/backup/KEY8/PROJECT-SERVICE-ID/2026-12-30/shop.dump.age .
   ```

2. Decrypt it: `age -d -i temuku-backup-key.txt -o shop.dump shop.dump.age`.
3. Go on by its kind:

| File | What to do |
|---|---|
| `globals.sql.age` | The roles of the Postgres with their passwords and grants, for a new server. Before the databases: `psql -U postgres -f globals.sql`. An error that `postgres` exists already is fine. |
| `DATABASE.dump.age` | `createdb -U postgres -O OWNER NEW`, then `pg_restore -U postgres --single-transaction -d NEW DATABASE.dump`. |
| `VOLUME.tar.gz.age` | Everything is in a folder with the name of the volume. Stop the app, then into an empty volume as root: `tar -xzpf VOLUME.tar.gz --numeric-owner --strip-components=1 -C /target`. |
| `dump.rdb.age` | See below. |
| `temuku.db.age`, `temuku.key.age` | The hub itself: "Restore the hub on a new server" in the [README](../../README.md#restore-the-hub-on-a-new-server), with these two files. |

A Redis that Temuku runs keeps an append-only file and does not read an RDB file beside it. Let it take the data from a second Redis that does, on the same Docker network. This replaces everything in the first:

```sh
mkdir rdb && mv dump.rdb rdb/ && chmod 644 rdb/dump.rdb
docker run -d --name old-redis --network NETWORK -v "$PWD/rdb:/data" redis:8-alpine redis-server --protected-mode no
docker exec CONTAINER redis-cli replicaof old-redis 6379
docker exec CONTAINER redis-cli info replication   # wait for master_link_status:up
docker exec CONTAINER redis-cli replicaof no one
docker rm -f old-redis && rm -r rdb
```

`CONTAINER` is `temuku-PROJECT-SERVICE-live`, and `NETWORK` is one that it is on. The second Redis has no password while it runs, so do this quickly and remove it.
