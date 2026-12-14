# Installing SalTyDB

A release is one archive per system, built with `tools\release.ps1` for every target listed in
`tools\release-targets.psd1`: `saltydb-<version>-windows-x64.zip` and
`saltydb-<version>-linux-x64.tar.gz`, each with its SHA-256 beside it. The server is built
profile-guided: a training program (`crates/saltydb-train`, not part of a release) is built
instrumented and run through the engine's main paths, and the server is then built with
what it recorded, which makes it 16% faster on those workloads and a sixth smaller than a
plain build. This needs the toolchain's `llvm-tools` component (`rustup component add
llvm-tools`; the Linux build adds it inside its container) and takes three builds where a
plain build takes one; `-NoPgo` builds plainly. The pipeline ends by
tagging the commit it built `v<version>` and pushing the branch and the tag to `origin`
(`-NoPush` keeps them local, `-NoTag` skips both); it checks at its start that the tag is
free and the remote within reach. An archive holds:

| | |
| --- | --- |
| `bin\saltydb` | the server (`.exe` on Windows) |
| `LICENSE.txt` | the GNU Affero General Public License, version 3, under which SalTyDB is licensed |
| `COMMERCIAL-LICENSE.md` | the commercial license offered for uses the GNU Affero General Public License does not suit |
| `THIRD-PARTY-NOTICES.txt` | the open-source components linked into the server, with their license texts and copyright notices |
| `sbom.cdx.json` | the software bill of materials (CycloneDX 1.5): the open-source crates the server is built from (those only used by the build marked as excluded), the standard library and the bundled C sources, with versions, licenses and checksums |
| `config\saltydb.example.json` | a configuration to start from. Its databases' processes start no programs and keep to their file directory (`Processes.AllowExecuteCommand` and `AllowFilesOutsideDirectory` are off there; the server's own defaults are on, as on TM1) |
| `docs\` | this documentation |

The migration tool (which copies a running TM1 model into SalTyDB and compares the two servers)
and the guided setup wizard are separate products under their own license; they are not part
of this repository or its releases.

## By hand

1. Unpack the archive into the install folder (`C:\SalTyDB`, `/opt/saltydb`) and create
   `data\` and `logs\` beside `bin\`.
2. Write `config\saltydb.json` (every section is in `config\saltydb.example.json`, every setting in
   [configuration](configuration.md)):

   ```json
   {
     "Server": { "BindAddress": "0.0.0.0", "Port": 8080,
                 "Tls": { "CertificateFile": "server.crt", "KeyFile": "server.key" } },
     "Logging": { "Directory": "../logs", "Level": "info" },
     "Databases": [
       { "Name": "Planning",
         "Storage": { "DataDirectory": "../data/Planning" },
         "Security": { "Mode": "Basic", "AdminUser": "Admin", "AdminPasswordHash": "$argon2id$..." } }
     ]
   }
   ```

   Relative paths are the configuration file's folder's. Make the administrator's password hash
   with `saltydb --hash-password` (it reads the password from its input), so the file holds no
   password. `Security.Mode` `None` makes every request an administrator: keep it to a private
   trial bound to `127.0.0.1` (the server refuses it on other addresses without
   [`Server.AllowUnauthenticatedAccess`](configuration.md#server)). Without `Server.Tls` the
   server speaks plain HTTP, and passwords and sessions can be read on the way: give it a
   certificate, or put it behind a proxy that speaks HTTPS.
3. Start it: `bin\saltydb --config config\saltydb.json`. The first database answers at
   `http://host:port/api/v1` as well as at `http://host:port/<database>/api/v1`; the others at
   their own path. Ctrl-C stops it in order.

Keep the install folder to the machine's administrators and the account the server runs as: the
configuration holds the hash of the administrator's first password and, on a cluster, its
secret. (A first password written as `AdminPassword` in clear text is replaced in the file by
its hash when the server starts, so the server's account writes the file and its folder for
that start: see [configuration](configuration.md#a-password-in-clear-text-in-the-file).) The
server does not encrypt the data folder: keep it on an encrypted volume
([data at rest](security.md#data-at-rest)).

## A cluster

Every machine gets the same install folder and a configuration with a `Cluster` section naming
every node ([configuration](configuration.md#cluster), [sharding](design/sharding.md)). The nodes
speak TLS to each other, each with a certificate that names it (`Cluster.Tls`; nodes on
different machines do not start without it, unless `Cluster.AllowUnencrypted` is set):
`saltydb --issue-node-certificate <id> --ca cluster-ca --out <folder>` makes the cluster's own
certificate authority once (`cluster-ca\ca.key` signs the certificate of a machine added later:
keep it to yourself) and a node's `node.pem`, `node.key` and `ca.pem`. Copy each node's files to
its `config\` folder and start the servers. Sharding is fixed when a database is created;
`saltydb.Rebalance` evens the shards out by cells afterwards.

## The service

**Windows.** Register the server with the service manager from an administrator console:

```powershell
sc.exe create SalTyDB binPath= "\"C:\SalTyDB\bin\saltydb.exe\" --service --config \"C:\SalTyDB\config\saltydb.json\"" start= auto DisplayName= "SalTyDB"
sc.exe failure SalTyDB reset= 86400 actions= restart/5000/restart/5000/restart/60000
sc.exe start SalTyDB
```

It runs under the local system account, starts with the machine, and is restarted after a
failure. Stopping the service (`sc stop SalTyDB`, the Services console, or shutting the machine
down) stops the server in order, as Ctrl-C does in a console. A service has no console: what
the server has to say, including why it could not start, is in the event log files under
`logs\`. To run it under another account, set it in the Services console (Log On) and give that
account write access to the install folder. `--service` is for the service manager only: in a
console, start the server without it.

**Linux.** A systemd unit, `/etc/systemd/system/saltydb.service`:

```ini
[Unit]
Description=SalTyDB
After=network-online.target

[Service]
User=saltydb
ExecStart=/opt/saltydb/bin/saltydb --config /opt/saltydb/config/saltydb.json
Restart=on-failure
RestartSec=5
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

then `systemctl daemon-reload && systemctl enable --now saltydb`. `systemctl stop saltydb`
stops the server in order.

Exclude the data folder from virus scanners and from backup agents that open files in place. On
Windows a file such a program holds open cannot be replaced, and the server replaces small files
(a checkpoint's name, a consensus group's vote) as part of making a change durable. It tries
again for a second; a file held longer fails the checkpoint or, on a cluster, stops that group on
the node until the server is restarted. Back the database up with its own backups (see below),
or from a snapshot of the volume.

## Containers

The repository's `Dockerfile` builds the server as a Linux image:

```bash
docker build -t saltydb .
docker run -p 8080:8080 -e SALTYDB_ADMIN_PASSWORD=choose-one -v saltydb-data:/var/lib/saltydb saltydb
```

The image is built profile-guided, as a release is (three builds in the container; add
`--build-arg PGO=0` for a plain build in a third of the time).

The server runs in the container as a user of its own (`saltydb`, uid 10001), not as root. A
volume that an earlier image wrote as root has to be given to that user once:

```bash
docker run --rm -u 0 -v saltydb-data:/var/lib/saltydb --entrypoint chown saltydb -R 10001:10001 /var/lib/saltydb
```

Without a configuration of its own the container serves one database, `SalTyDB`, on port
8080, with users and passwords (`Security.Mode` `Basic`), and keeps data and logs under
`/var/lib/saltydb`. The administrator `Admin` signs in first with the password
`SALTYDB_ADMIN_PASSWORD` gives, or the first line of the file `SALTYDB_ADMIN_PASSWORD_FILE`
names (a Docker secret: `/run/secrets/...`); without either, and while the database has no
administrator, the server does not start. Change the password after the first login. Mount a
configuration at `/etc/saltydb/saltydb.json` for anything else (bind to `0.0.0.0` inside a
container). `docker stop` stops the server in order. `tools/docker/compose.yaml` runs a
cluster of three nodes, each with its own configuration (`tools/docker/node-*.json`); see
[testing](testing.md#a-cluster-in-containers).

## Afterwards

* Clients talk to `http://<host>:<port>/api/v1` exactly as to a TM1 server's REST API
  ([rest-api](rest-api.md), [tm1-compatibility](tm1-compatibility.md)); TM1 MDX, rules and
  processes run as they are.
* Change the administrator's password after the first login (`Users('Admin')` PATCH with
  `Password`), and add users and groups ([security](security.md)).
* Every setting is in `config\saltydb.json` ([configuration](configuration.md)); restart the
  server after a change.
* Data lives in `data\<database>`. Set `Storage.BackupDirectory` and `Storage.BackupEveryHours`
  for backups taken while the server runs, each checked before it is kept, or take one with
  `POST /api/v1/saltydb.Backup`; `saltydb --verify-backup <folder>` checks one again
  ([storage-and-recovery](storage-and-recovery.md#backups)). Put the backups on another disk.
  Otherwise copy the data folder with the server stopped, or from a snapshot of the volume: a
  copy made file by file while the server writes is not what a stop or a crash leaves, and may
  open with the changes of its last moments missing, or not open.
