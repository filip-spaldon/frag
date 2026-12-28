# frag-server and team workspaces

A server is only needed to share notes, sessions and skills with others or between machines. It runs with Docker Compose: `frag-server` and PostgreSQL with pgvector. It listens on
`127.0.0.1:8787` only; a reverse proxy or an SSH tunnel leads to it.

## Install

Build it from the repository. `frag server init` writes a compose file for a ready image `ghcr.io/filip-spaldon/frag-server:v<version>`; use it only if
`docker pull` of that image works.

```sh
git clone --branch vX.Y.Z https://github.com/filip-spaldon/frag && cd frag/crates/frag-server   # the version of the clients
cp .env.example .env && chmod 600 .env
```

In `.env` set `FRAG_PG_PASSWORD` and `FRAG_BOOTSTRAP_SECRET` (each `openssl rand -hex 32`; write them into the file, do not print them), and:

| Reached by | `FRAG_PUBLIC_URL` | `FRAG_TRUST_PROXY` |
|---|---|---|
| HTTPS proxy | `https://frag.example.com` | `true` |
| SSH tunnel `ssh -N -L 127.0.0.1:8787:127.0.0.1:8787 user@server` | `http://127.0.0.1:8787` | `false` |

Caddy, on the same machine. It sets the forwarded headers itself and drops those of the client:

```
frag.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

```sh
docker compose up -d --build
docker compose ps            # both healthy
```

Do not publish port 8787 or the one of PostgreSQL, and do not use `--allow-insecure-http` over a network.

## First admin, tokens, joining

1. The user opens `FRAG_PUBLIC_URL/admin`, enters `FRAG_BOOTSTRAP_SECRET`, makes the admin account and a workspace, and issues one token for each member (`rw` or `ro`). It is shown once.
2. On each client, the user in a terminal (it asks for the token):
   ```sh
   frag workspace join https://frag.example.com --workspace WORKSPACE_ID --projects shop
   frag workspace sync
   frag workspace ls
   ```

**Warn before joining:** from then on new sessions in the folders of these projects are shared with the team by themselves (the dialog, without what tools printed, filtered for secrets).
`p` in frag's list makes one private and withdraws it. `frag session share ID --workspace W --dry-run` shows what would go.

Also: `frag memory publish NOTE --workspace W --dry-run`, `frag workspace instructions set`, `frag workspace skill push`. `frag workspace rm NAME` leaves a workspace.

## Update

Update the server before the clients. In `crates/frag-server`:

```sh
./deploy/backup.sh /path/to/pre-update.dump
git fetch --tags && git checkout vX.Y.Z
docker compose up -d --build       # migrations run at the start
```

From 0.10 or older each client joins its workspaces again.

## Move to another machine

1. Old machine: stop `frag-server` but leave `postgres` running (`docker compose stop frag-server`), then `./deploy/backup.sh /path/to/frag.dump`. From here on nothing new gets lost.
2. Copy the dump and `.env` over SSH. Both are secret (mode 0600).
3. New machine: the same version of the repository and the `.env`, then only the database: `docker compose up -d --wait postgres`.
4. `./deploy/restore.sh /path/to/frag.dump frag_recovered`. It makes a new database and stops if the name exists. Set `FRAG_PG_DB=frag_recovered` in `.env`.
5. `docker compose up -d --build`, move DNS or the proxy, check `/admin` and `frag workspace sync` on one client.
6. Keep the old volume until the user has checked it. `docker compose down -v` deletes the data; only the user decides that.

With the same address, tokens and members stay valid. A **copy** that lives on beside the old server needs a new identity and new tokens: see "Team workspaces" in the README of the repository.
