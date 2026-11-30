#!/usr/bin/env bash
# Isolated MySQL integration entry.
#
# Starts a throwaway MySQL/MariaDB container on a private Docker network, creates
# the rw/ro accounts and the read-only fixture, runs `tests/mysql_driver.rs`
# inside the pinned Rust image, then removes the container and network on exit
# (including Ctrl-C).
#
# Usage: scripts/mysqltest.sh
#        MCPDB_MYSQLTEST_IMAGE=mariadb:11.4 scripts/mysqltest.sh
#
# Override with MCPDB_MYSQLTEST_IMAGE, MCPDB_RUST_IMAGE, MCPDB_RUST_TOOLCHAIN,
# MCPDB_TEST_TIMEOUT.
#
# The fixture and accounts are recreated on every run; nothing outside the
# throwaway container and its private network is touched.

set -euo pipefail
export MSYS_NO_PATHCONV=1

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
ROOT_WIN=$(cd "$ROOT" && pwd -W 2>/dev/null || cygpath -w "$ROOT")
HASH=$(printf '%s' "$ROOT" | cksum | awk '{print $1}')
RUST_IMAGE=${MCPDB_RUST_IMAGE:-rust:1.89-slim-bookworm}
MYSQL_IMAGE=${MCPDB_MYSQLTEST_IMAGE:-mysql:8.4}
TOOLCHAIN=${MCPDB_RUST_TOOLCHAIN:-1.89.0}
REGISTRY_VOL=${MCPDB_CARGO_REGISTRY_VOL:-mcpdb-cargo-registry}
TARGET_VOL=${MCPDB_CARGO_TARGET_VOL:-mcpdb-cargo-target-$HASH}
TIMEOUT=${MCPDB_TEST_TIMEOUT:-900}
NAME="mcpdb-mysqltest-$$"
NET="mcpdb-mysqltest-net-$$"
CID=""

cleanup() {
  if [ -n "$CID" ]; then
    docker rm -f "$CID" >/dev/null 2>&1 || true
    echo "mysqltest: removed $CID"
  fi
  if [ -n "$NET" ]; then
    docker network rm "$NET" >/dev/null 2>&1 || true
  fi
}
on_signal() {
  cleanup
  exit 130
}
trap cleanup EXIT
trap on_signal INT TERM

command -v docker >/dev/null 2>&1 || { echo "mysqltest: docker is required" >&2; exit 2; }
docker info >/dev/null 2>&1 || { echo "mysqltest: docker daemon is not reachable" >&2; exit 2; }

echo "== mysqltest: starting $MYSQL_IMAGE =="
docker network create "$NET" >/dev/null
docker run -d --name "$NAME" --network "$NET" \
  -e MYSQL_ROOT_PASSWORD=rootpass \
  -e MARIADB_ROOT_PASSWORD=rootpass \
  -e MYSQL_DATABASE=mcpdb_test \
  -e MARIADB_DATABASE=mcpdb_test \
  "$MYSQL_IMAGE" >/dev/null
CID=$NAME

ready=0
for _ in $(seq 1 120); do
  if docker exec -e MYSQL_PWD=rootpass "$CID" \
    mysql -h127.0.0.1 -P3306 -uroot -Nse \
      "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = 'mcpdb_test'" \
      2>/dev/null | grep -qx mcpdb_test; then
    ready=1
    break
  fi
  sleep 1
done
[ "$ready" -eq 1 ] || { echo "mysqltest: MySQL did not become ready" >&2; exit 1; }

echo "== mysqltest: creating accounts and fixtures =="
docker exec -i -e MYSQL_PWD=rootpass "$CID" mysql -uroot <<'SQL'
CREATE USER 'mcpdb_rw'@'%' IDENTIFIED BY 'rwpass';
CREATE USER 'mcpdb_ro'@'%' IDENTIFIED BY 'ropass';
GRANT ALL PRIVILEGES ON mcpdb_test.* TO 'mcpdb_rw'@'%';
GRANT SELECT ON mcpdb_test.* TO 'mcpdb_ro'@'%';
FLUSH PRIVILEGES;
USE mcpdb_test;
CREATE TABLE readonly_fixture (id BIGINT PRIMARY KEY, name VARCHAR(64) NOT NULL);
INSERT INTO readonly_fixture (id, name) VALUES (1, 'one'), (2, 'two');
SQL

RW_DSN="mysql://mcpdb_rw:rwpass@$NAME:3306/mcpdb_test"
RO_DSN="mysql://mcpdb_ro:ropass@$NAME:3306/mcpdb_test"

echo
echo "== mysqltest: mysql_driver =="
timeout "$TIMEOUT" docker run --rm \
  --network "$NET" \
  -e RUSTUP_TOOLCHAIN="$TOOLCHAIN" \
  -e MCPDB_TEST_MYSQL_DSN="$RW_DSN" \
  -e MCPDB_TEST_MYSQL_RO_DSN="$RO_DSN" \
  -v "$ROOT_WIN:/work" \
  -v "$REGISTRY_VOL:/usr/local/cargo/registry" \
  -v "$TARGET_VOL:/work/target" \
  -w /work "$RUST_IMAGE" \
  cargo test --locked --test mysql_driver -- --ignored

echo
echo "mysqltest: mysql_driver passed"
