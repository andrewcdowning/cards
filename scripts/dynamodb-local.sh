#!/bin/sh
# Downloads DynamoDB Local (AWS's own build) into target/dynamodb-local, checking its published SHA-256, so that
# `cargo test --test dynamodb` can start it. Needs Java 17 or later to run (for example `brew install openjdk@17`).
set -eu
cd "$(dirname "$0")/.."
dest=target/dynamodb-local
url=https://d1ni2b6xgvw0s0.cloudfront.net/v2.x/dynamodb_local_latest.tar.gz
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl -sSfL -o "$tmp/ddb.tar.gz" "$url"
curl -sSfL -o "$tmp/ddb.tar.gz.sha256" "$url.sha256"
want=$(cut -d' ' -f1 < "$tmp/ddb.tar.gz.sha256")
got=$(shasum -a 256 "$tmp/ddb.tar.gz" | cut -d' ' -f1)
if [ "$want" != "$got" ]; then
  echo "checksum mismatch: expected $want, got $got" >&2
  exit 1
fi
mkdir -p "$dest"
tar -xzf "$tmp/ddb.tar.gz" -C "$dest"
echo "DynamoDB Local is in $dest"
