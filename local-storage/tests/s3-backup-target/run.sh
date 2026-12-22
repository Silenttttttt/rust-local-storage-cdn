#!/usr/bin/env bash
# Black-box proof of the S3 API as a backup target (pgBackRest) and write-once audit store, against
# a real container (the image under test) with Postgres, the cluster's settings (zstd compression
# and deduplication on, memory cache), driven by the real aws-cli and, through a gateway that maps
# `/` to `/v2/` (how pgBackRest reaches it), a client that can't take a path prefix.
#
#   IMAGE=local-storage:s3-backup-test local-storage/tests/s3-backup-target/run.sh
#
# Throwaway everything (network, containers, volumes); nothing outside them is touched.
set -euo pipefail
IMAGE=${IMAGE:-local-storage:s3-backup-test}
AWS=amazon/aws-cli:2.27.50
PG=postgres:16-alpine
CADDY=caddy:2.10.0
NET=ls-s3-proof
P=ls-s3-proof
WORK=$(mktemp -d)
ADMIN_AK=admin-key ADMIN_SK=$(openssl rand -hex 24)
B_AK=truco-backup B_SK=$(openssl rand -hex 24)
A_AK=truco-anchor A_SK=$(openssl rand -hex 24)
PASS=0
cleanup() {
  [ -n "${KEEP:-}" ] && return 0
  docker rm -f $P-ls $P-pg $P-gw >/dev/null 2>&1 || true
  docker network rm $NET >/dev/null 2>&1 || true
  docker volume rm $P-storage >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
cleanup
mkdir -p "$WORK"
ok() { PASS=$((PASS + 1)); echo "PASS: $*"; }
bad() { echo "FAIL: $*"; exit 1; }
expect_fail() { local what=$1; shift; if "$@" >"$WORK/out" 2>&1; then cat "$WORK/out"; bad "$what (succeeded)"; fi; grep -q "${CODE:-.}" "$WORK/out" || { cat "$WORK/out"; bad "$what (wrong error)"; }; ok "$what"; }

docker network create $NET >/dev/null
docker run -d --name $P-pg --network $NET -e POSTGRES_PASSWORD=pg -e POSTGRES_DB=local_storage $PG >/dev/null
until docker exec $P-pg pg_isready -U postgres >/dev/null 2>&1; do sleep 1; done
KEYS=$(printf '[{"access_key":"%s","secret_key":"%s","buckets":["truco-backups"],"actions":["read","write","delete","list"]},{"access_key":"%s","secret_key":"%s","buckets":["truco-anchor"],"actions":["read","write","list"]}]' "$B_AK" "$B_SK" "$A_AK" "$A_SK")
start_ls() {
  docker run -d --name $P-ls --network $NET \
    -e PORT=8080 -e POSTGRES_HOST=$P-pg -e POSTGRES_PORT=5432 -e POSTGRES_DB=local_storage \
    -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD=pg -e ENABLE_REDIS=false -e CACHE_BACKEND=memory \
    -e STORAGE_PATH=/storage -e MAX_FILE_SIZE=1073741824 -e ENABLE_COMPRESSION=true \
    -e COMPRESSION_ALGORITHM=zstd -e COMPRESSION_MIN_SIZE=1024 -e ENABLE_DEDUPLICATION=true \
    -e ENABLE_ENCRYPTION=false -e S3_REGION=us-east-1 \
    -e S3_ACCESS_KEY=$ADMIN_AK -e S3_SECRET_KEY=$ADMIN_SK -e "S3_KEYS=$KEYS" -e S3_ACCEPT_UNPREFIXED_PATH=true \
    -v $P-storage:/storage "$IMAGE" >/dev/null
  for _ in $(seq 1 60); do
    docker run --rm --network $NET curlimages/curl:8.11.1 -fsS http://$P-ls:8080/health >/dev/null 2>&1 && return 0
    sleep 1
  done
  docker logs $P-ls | tail -20; bad "local-storage didn't become healthy"
}
start_ls
# Migrations run in the background after the listener: wait for the new tables.
for _ in $(seq 1 60); do
  docker exec $P-pg psql -U postgres -d local_storage -Atc "select to_regclass('object_locks')" | grep -q object_locks && break
  sleep 1
done
ok "local-storage up, migration 004 applied"

aws() { local ak=$1 sk=$2; shift 2; docker run --rm -i --network $NET -v "$WORK:/w" -e AWS_ACCESS_KEY_ID=$ak -e AWS_SECRET_ACCESS_KEY=$sk -e AWS_DEFAULT_REGION=us-east-1 -e AWS_REQUEST_CHECKSUM_CALCULATION=when_required -e AWS_RESPONSE_CHECKSUM_VALIDATION=when_required $AWS --endpoint-url http://$P-ls:8080/v2 "$@"; }
admin() { aws $ADMIN_AK $ADMIN_SK "$@"; }
bk() { aws $B_AK $B_SK "$@"; }
an() { aws $A_AK $A_SK "$@"; }

# ---- A. keys and buckets ----
admin s3api create-bucket --bucket truco-backups >/dev/null
admin s3api create-bucket --bucket truco-anchor --object-lock-enabled-for-bucket >/dev/null
admin s3api create-bucket --bucket other-bucket >/dev/null
ok "admin creates buckets (one with Object Lock)"
admin s3api get-object-lock-configuration --bucket truco-anchor | grep -q Enabled && ok "anchor bucket reports Object Lock" || bad "object-lock config"
echo hello > "$WORK/hello.txt"
bk s3 cp /w/hello.txt s3://truco-backups/a/hello.txt >/dev/null && ok "backup key writes its bucket"
[ "$(bk s3 cp s3://truco-backups/a/hello.txt - 2>/dev/null)" = hello ] && ok "backup key reads its bucket" || bad "read back"
CODE=AccessDenied expect_fail "backup key refused on another bucket" bk s3 cp /w/hello.txt s3://other-bucket/x
CODE=AccessDenied expect_fail "backup key refused on the anchor bucket" bk s3 ls s3://truco-anchor
CODE=AccessDenied expect_fail "scoped key can't create buckets" bk s3api create-bucket --bucket new-bucket
CODE=AccessDenied expect_fail "scoped key can't delete buckets" bk s3api delete-bucket --bucket truco-backups
[ "$(bk s3api list-buckets --query 'Buckets[].Name' --output text)" = truco-backups ] && ok "scoped key lists only its bucket" || bad "list-buckets scope"
CODE=AccessDenied expect_fail "anchor key can't delete" an s3api delete-object --bucket truco-anchor --key whatever
CODE=SignatureDoesNotMatch expect_fail "unknown key refused" aws nobody "$(openssl rand -hex 24)" s3 ls s3://truco-backups
CODE=SignatureDoesNotMatch expect_fail "wrong secret refused" aws $B_AK "$(openssl rand -hex 24)" s3 ls s3://truco-backups
CODE=InvalidRequest expect_fail "key ../ can't escape its bucket" bk s3api put-object --bucket truco-backups --key ../other-bucket/escape.txt --body /w/hello.txt
CODE=InvalidRequest expect_fail "key a/../../ can't escape its bucket" bk s3api put-object --bucket truco-backups --key a/../../escape.txt --body /w/hello.txt
docker exec $P-ls sh -c 'find / -name escape.txt 2>/dev/null' | grep -q . && bad "an escape file was written" || ok "no file written outside the bucket"
[ "$(docker exec $P-pg psql -U postgres -d local_storage -Atc "select count(*) from files where key like '%..%'")" = 0 ] && ok "no traversal key recorded (dedup path included)" || bad "a traversal key was recorded"

# ---- B. listing ----
mkdir -p "$WORK/tree/archive/truco/18-1/0000000100000000" "$WORK/tree/backup/truco/20261222-001500F_20261223-020000D" "$WORK/tree/backup/truco/20261222-001500FX" "$WORK/tree/odd"
for i in $(seq -w 1 1100); do echo "wal $i" > "$WORK/tree/archive/truco/18-1/0000000100000000/0000000100000000000$i-x.zst"; done
echo m > "$WORK/tree/backup/truco/20261222-001500F_20261223-020000D/backup.manifest"
echo m > "$WORK/tree/backup/truco/20261222-001500FX/backup.manifest"
echo i > "$WORK/tree/backup/truco/backup.info"
echo s > "$WORK/tree/odd/a b+c%d.txt"
bk s3 sync /w/tree s3://truco-backups/t/ --only-show-errors
COUNT=$(bk s3 ls s3://truco-backups/t/ --recursive | wc -l)
[ "$COUNT" = 1104 ] && ok "1,104 keys listed recursively across 2 pages (aws s3 ls, encoding-type=url)" || bad "recursive count $COUNT"
bk s3 ls s3://truco-backups/t/odd/ | grep -q 'a b+c%d.txt' && ok "key with space, + and % round-trips through url encoding" || bad "odd key"
P1=$(bk s3api list-objects-v2 --bucket truco-backups --prefix t/backup/truco/ --delimiter / --output json)
echo "$P1" | grep -q '"t/backup/truco/20261222-001500F_20261223-020000D/"' && echo "$P1" | grep -q '"t/backup/truco/20261222-001500FX/"' \
  && echo "$P1" | grep -q '"t/backup/truco/backup.info"' && ok "delimiter: CommonPrefixes + keys" || { echo "$P1"; bad "delimiter listing"; }
P2=$(bk s3api list-objects-v2 --bucket truco-backups --prefix t/backup/truco/20261222-001500F_ --output json)
echo "$P2" | grep -q 001500FX && { echo "$P2"; bad "_ in a prefix matched as a wildcard"; } || ok "_ in a prefix is literal"
N=$(bk s3api list-objects-v2 --bucket truco-backups --prefix t/archive/ --page-size 100 --query 'length(Contents)' --output json)
[ "$N" = 1100 ] && ok "1,100 keys through 11 pages of 100 (continuation tokens)" || bad "paged count $N"
ORDER=$(bk s3api list-objects-v2 --bucket truco-backups --prefix t/ --query 'Contents[].Key' --output text | tr '\t' '\n')
[ "$ORDER" = "$(echo "$ORDER" | LC_ALL=C sort)" ] && ok "keys in byte order" || bad "order"

# ---- C. large objects, multipart, ranges ----
head -c 41943040 /dev/urandom > "$WORK/big.bin"   # 40 MiB: aws-cli sends 5 parts of 8 MiB
bk s3 cp /w/big.bin s3://truco-backups/big.bin --only-show-errors
bk s3 cp s3://truco-backups/big.bin /w/big.back --only-show-errors
cmp -s "$WORK/big.bin" "$WORK/big.back" && ok "40 MiB multipart upload + download identical" || bad "multipart bytes"
[ "$(bk s3api head-object --bucket truco-backups --key big.bin --query ContentLength --output text)" = 41943040 ] && ok "HEAD size = original size (not the compressed size)" || bad "head size"
bk s3api get-object --bucket truco-backups --key big.bin --range bytes=1000-1999 /w/range.bin >/dev/null
cmp -s "$WORK/range.bin" <(tail -c +1001 "$WORK/big.bin" | head -c 1000) && ok "ranged GET" || bad "range"
head -c 5242880 /dev/urandom > "$WORK/five.bin"
bk s3api put-object --bucket truco-backups --key five.bin --body /w/five.bin >/dev/null && ok "5 MiB single PUT (over axum's 2 MB default)"
UID_=$(bk s3api create-multipart-upload --bucket truco-backups --key abort.bin --query UploadId --output text)
bk s3api upload-part --bucket truco-backups --key abort.bin --upload-id "$UID_" --part-number 1 --body /w/hello.txt >/dev/null
bk s3api abort-multipart-upload --bucket truco-backups --key abort.bin --upload-id "$UID_"
CODE=NoSuchUpload expect_fail "aborted upload is gone" bk s3api complete-multipart-upload --bucket truco-backups --key abort.bin --upload-id "$UID_" --multipart-upload 'Parts=[{PartNumber=1,ETag="x"}]'
UID_=$(bk s3api create-multipart-upload --bucket truco-backups --key bad.bin --query UploadId --output text)
bk s3api upload-part --bucket truco-backups --key bad.bin --upload-id "$UID_" --part-number 1 --body /w/hello.txt >/dev/null
CODE=InvalidPart expect_fail "complete with a wrong part ETag refused" bk s3api complete-multipart-upload --bucket truco-backups --key bad.bin --upload-id "$UID_" --multipart-upload 'Parts=[{PartNumber=1,ETag="00000000000000000000000000000000"}]'
docker exec $P-ls ls /storage/.multipart | grep -q "$UID_" && ok "parts kept on disk until complete/abort" || bad "part dir"

# ---- D. integrity, conditional writes ----
CODE=BadDigest expect_fail "wrong Content-MD5 refused" bk s3api put-object --bucket truco-backups --key md5.txt --body /w/hello.txt --content-md5 1B2M2Y8AsgTpgAmY7PhCfg==
bk s3api put-object --bucket truco-backups --key once.txt --body /w/hello.txt --if-none-match '*' >/dev/null && ok "If-None-Match * writes a new key"
CODE=PreconditionFailed expect_fail "If-None-Match * refuses an existing key" bk s3api put-object --bucket truco-backups --key once.txt --body /w/hello.txt --if-none-match '*'
bk s3api delete-objects --bucket truco-backups --delete '{"Objects":[{"Key":"t/odd/a b+c%d.txt"},{"Key":"missing"}],"Quiet":true}' >/dev/null
bk s3 ls s3://truco-backups/t/odd/ | grep -q 'a b+c' && bad "bulk delete" || ok "DeleteObjects (quiet) removes keys"

# ---- E. write-once ----
UNTIL=$(date -u -d '+2 days' +%Y-%m-%dT%H:%M:%SZ)
an s3api put-object --bucket truco-anchor --key heads/0001.json --body /w/hello.txt --content-md5 "$(openssl md5 -binary "$WORK/hello.txt" | base64)" --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL" >/dev/null
ok "anchor key writes a COMPLIANCE-locked object"
an s3api get-object-retention --bucket truco-anchor --key heads/0001.json | grep -q COMPLIANCE && ok "GetObjectRetention" || bad "retention"
an s3api head-object --bucket truco-anchor --key heads/0001.json | grep -q '"ObjectLockMode": "COMPLIANCE"' && ok "HEAD shows the lock" || bad "head lock"
CODE=AccessDenied expect_fail "admin can't delete a locked object" admin s3api delete-object --bucket truco-anchor --key heads/0001.json
CODE=AccessDenied expect_fail "admin can't overwrite a locked object" admin s3api put-object --bucket truco-anchor --key heads/0001.json --body /w/hello.txt
CODE=AccessDenied expect_fail "admin can't copy over a locked object" admin s3api copy-object --bucket truco-anchor --key heads/0001.json --copy-source truco-backups/a/hello.txt
CODE=AccessDenied expect_fail "admin can't delete the bucket holding it" admin s3api delete-bucket --bucket truco-anchor
CODE=NotImplemented expect_fail "no API shortens a retention" admin s3api put-object-retention --bucket truco-anchor --key heads/0001.json --retention "Mode=COMPLIANCE,RetainUntilDate=2026-01-01T00:00:00Z" --bypass-governance-retention
DELETE_REST=$(docker run --rm --network $NET curlimages/curl:8.11.1 -s -o /dev/null -w '%{http_code}' -X DELETE http://$P-ls:8080/buckets/truco-anchor/files/heads/0001.json)
[ "$DELETE_REST" = 403 ] && ok "the REST API's delete is refused too (403)" || bad "REST delete gave $DELETE_REST"
CODE=InvalidRequest expect_fail "a lock without an integrity header refused" an s3api put-object --bucket truco-anchor --key heads/0002.json --body /w/hello.txt --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL"
CODE=InvalidRequest expect_fail "a lock in a bucket without Object Lock refused" admin s3api put-object --bucket other-bucket --key l.txt --body /w/hello.txt --content-md5 "$(openssl md5 -binary "$WORK/hello.txt" | base64)" --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL"
docker restart $P-ls >/dev/null; sleep 2; until docker run --rm --network $NET curlimages/curl:8.11.1 -fsS http://$P-ls:8080/health >/dev/null 2>&1; do sleep 1; done
CODE=AccessDenied expect_fail "the lock survives a restart" admin s3api delete-object --bucket truco-anchor --key heads/0001.json
[ "$(an s3 cp s3://truco-anchor/heads/0001.json - 2>/dev/null)" = hello ] && ok "locked object intact" || bad "locked content"

# ---- F. a client that can't take a path prefix, through a gateway mapping / to /v2/ ----
cat > "$WORK/Caddyfile" <<EOF
:80 {
	rewrite * /v2{uri}
	reverse_proxy $P-ls:8080
}
EOF
docker run -d --name $P-gw --network $NET -v "$WORK/Caddyfile:/etc/caddy/Caddyfile:ro" $CADDY >/dev/null
sleep 2
gw() { docker run --rm -i --network $NET -v "$WORK:/w" -e AWS_ACCESS_KEY_ID=$B_AK -e AWS_SECRET_ACCESS_KEY=$B_SK -e AWS_DEFAULT_REGION=us-east-1 -e AWS_REQUEST_CHECKSUM_CALCULATION=when_required $AWS --endpoint-url http://$P-gw:80 "$@"; }
gw s3 cp /w/hello.txt s3://truco-backups/via-gateway.txt >/dev/null && [ "$(gw s3 cp s3://truco-backups/via-gateway.txt - 2>/dev/null)" = hello ] && ok "signed for / , served at /v2/ through the gateway" || bad "gateway"
gw s3 cp /w/big.bin s3://truco-backups/gw-big.bin --only-show-errors && gw s3 cp s3://truco-backups/gw-big.bin /w/gw-big.back --only-show-errors && cmp -s "$WORK/big.bin" "$WORK/gw-big.back" && ok "multipart through the gateway" || bad "gateway multipart"

# ---- G. review fixes (2026-12-22) ----
md5b() { openssl md5 -binary "$1" | base64; }
CURL=curlimages/curl:8.11.1
scurl() { local ak=$1 sk=$2; shift 2; docker run --rm -i --network $NET -v "$WORK:/w" $CURL -s --aws-sigv4 "aws:amz:us-east-1:s3" --user "$ak:$sk" "$@"; }
# Dedup: an object locked with the same bytes as another key must not follow that key's rewrites.
printf 'same-bytes-X' > "$WORK/x.txt"; printf 'other-bytes-Y' > "$WORK/y.txt"
an s3api put-object --bucket truco-anchor --key dd/u --body /w/x.txt >/dev/null
an s3api put-object --bucket truco-anchor --key dd/k --body /w/x.txt --content-md5 "$(md5b "$WORK/x.txt")" --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL" >/dev/null
an s3api put-object --bucket truco-anchor --key dd/u --body /w/y.txt >/dev/null
[ "$(an s3 cp s3://truco-anchor/dd/k - 2>/dev/null)" = same-bytes-X ] && ok "a locked duplicate keeps its bytes when the original is rewritten" || bad "dedup rewrote a locked object"
[ "$(an s3 cp s3://truco-anchor/dd/u - 2>/dev/null)" = other-bytes-Y ] && ok "the rewritten original reads its new bytes" || bad "original"
bk s3api put-object --bucket truco-backups --key dd/x --body /w/x.txt >/dev/null
an s3api put-object --bucket truco-anchor --key dd/k2 --body /w/x.txt --content-md5 "$(md5b "$WORK/x.txt")" --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL" >/dev/null
bk s3api put-object --bucket truco-backups --key dd/x --body /w/y.txt >/dev/null
bk s3api delete-object --bucket truco-backups --key dd/x >/dev/null
[ "$(an s3 cp s3://truco-anchor/dd/k2 - 2>/dev/null)" = same-bytes-X ] && ok "the backup key can't change a locked anchor through a duplicate in its own bucket" || bad "cross-bucket dedup"
[ "$(docker exec $P-pg psql -U postgres -d local_storage -Atc "select count(*) from (select file_path from files group by file_path having count(*)>1) s")" = 0 ] && ok "no two objects share a file path" || bad "shared file paths"
# Temp files: writing key c must not touch key c.tmp.
printf 'locked-Z' > "$WORK/z.txt"
an s3api put-object --bucket truco-anchor --key tmp/c.tmp --body /w/z.txt --content-md5 "$(md5b "$WORK/z.txt")" --object-lock-mode COMPLIANCE --object-lock-retain-until-date "$UNTIL" >/dev/null
an s3api put-object --bucket truco-anchor --key tmp/c --body /w/y.txt >/dev/null
[ "$(an s3 cp s3://truco-anchor/tmp/c.tmp - 2>/dev/null)" = locked-Z ] && ok "writing c leaves the locked c.tmp intact" || bad "temp collision"
# A huge X-Ttl-Seconds is a 400, not a crash.
TTL_CODE=$(scurl $B_AK $B_SK -o /dev/null -w '%{http_code}' -X PUT -H 'x-ttl-seconds: 9223372036854775807' --data-binary @/w/hello.txt http://$P-ls:8080/v2/truco-backups/ttl.txt)
[ "$TTL_CODE" = 400 ] && ok "a huge X-Ttl-Seconds is refused (400)" || bad "ttl gave $TTL_CODE"
docker run --rm --network $NET $CURL -fsS http://$P-ls:8080/health >/dev/null && ok "still up after it" || bad "the ttl header killed the server"
# Unsigned large bodies are refused before they are read.
head -c 8388608 /dev/urandom > "$WORK/8m.bin"
FORGED='Authorization: AWS4-HMAC-SHA256 Credential=truco-backup/20261222/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=0000000000000000000000000000000000000000000000000000000000000000'
NOW=$(date -u +%Y%m%dT%H%M%SZ)
C1=$(docker run --rm -i --network $NET -v "$WORK:/w" $CURL -s -o /dev/null -w '%{http_code}' -X PUT -H "$FORGED" -H "x-amz-date: $NOW" -H "x-amz-content-sha256: $(sha256sum "$WORK/8m.bin" | cut -d' ' -f1)" --data-binary @/w/8m.bin http://$P-ls:8080/v2/truco-backups/forged.bin)
[ "$C1" = 403 ] && ok "a forged signature on an 8 MiB PUT is refused (403)" || bad "forged PUT gave $C1"
C2=$(docker run --rm -i --network $NET -v "$WORK:/w" $CURL -s -o /dev/null -w '%{http_code}' -X PUT --data-binary @/w/8m.bin http://$P-ls:8080/v2/truco-backups/anon.bin)
[ "$C2" = 403 ] && ok "an anonymous 8 MiB PUT is refused (403)" || bad "anonymous PUT gave $C2"
C3=$(scurl $B_AK $B_SK -o /dev/null -w '%{http_code}' -X PUT -H 'x-amz-content-sha256:' --data-binary @/w/8m.bin http://$P-ls:8080/v2/truco-backups/undeclared.bin)
[ "$C3" = 403 ] && ok "a body over 1 MiB without x-amz-content-sha256 is refused" || bad "undeclared hash gave $C3"
bk s3 cp /w/8m.bin s3://truco-backups/8m.bin --only-show-errors && ok "a signed 8 MiB PUT still works" || bad "signed 8 MiB"
# Retention is capped.
CODE=InvalidRequest expect_fail "a lock beyond S3_MAX_RETENTION_DAYS is refused" an s3api put-object --bucket truco-anchor --key far.json --body /w/hello.txt --content-md5 "$(md5b "$WORK/hello.txt")" --object-lock-mode COMPLIANCE --object-lock-retain-until-date 9999-01-01T00:00:00Z
# Open multipart uploads per key are capped.
OPEN=$(docker exec $P-pg psql -U postgres -d local_storage -Atc "select count(*) from multipart_uploads where access_key='$B_AK'")
: > "$WORK/uploads"
for i in $(seq $((OPEN + 1)) 16); do bk s3api create-multipart-upload --bucket truco-backups --key mp/$i --query UploadId --output text >> "$WORK/uploads"; done
CODE=InvalidRequest expect_fail "a 17th open multipart upload is refused ($OPEN were already open)" bk s3api create-multipart-upload --bucket truco-backups --key mp/17
i=$((OPEN + 1)); while read -r id; do bk s3api abort-multipart-upload --bucket truco-backups --key mp/$i --upload-id "$id"; i=$((i + 1)); done < "$WORK/uploads"
bk s3api create-multipart-upload --bucket truco-backups --key mp/again >/dev/null && ok "aborting frees the slots" || bad "abort didn't free"
# Rows aliased by an older version get their own file at the next start.
printf 'LEGACY' > "$WORK/leg.txt"
bk s3api put-object --bucket truco-backups --key leg/a --body /w/leg.txt >/dev/null
docker exec $P-pg psql -U postgres -d local_storage -qc "create temp table t as select * from files where bucket='truco-backups' and key='leg/a'; update t set id=gen_random_uuid(), key='leg/b', filename='b'; insert into files select * from t;"
docker restart $P-ls >/dev/null; sleep 2; until docker run --rm --network $NET $CURL -fsS http://$P-ls:8080/health >/dev/null 2>&1; do sleep 1; done
for _ in $(seq 1 30); do
  [ "$(docker exec $P-pg psql -U postgres -d local_storage -Atc "select file_path from files where bucket='truco-backups' and key='leg/b'")" = /storage/truco-backups/leg/b ] && break
  sleep 1
done
[ "$(docker exec $P-pg psql -U postgres -d local_storage -Atc "select file_path from files where bucket='truco-backups' and key='leg/b'")" = /storage/truco-backups/leg/b ] && ok "a legacy alias gets its own file at start" || bad "alias repair"
bk s3api put-object --bucket truco-backups --key leg/a --body /w/y.txt >/dev/null
[ "$(bk s3 cp s3://truco-backups/leg/b - 2>/dev/null)" = LEGACY ] && ok "and keeps its bytes when the original is rewritten" || bad "legacy alias bytes"
# The gateway never reaches the REST API, whatever the path.
for path in '/../buckets' '/truco-backups/../../buckets' '/%2e%2e/buckets'; do
  GW=$(docker run --rm --network $NET $CURL -s --path-as-is -w '%{http_code}' "http://$P-gw:80$path" -o /dev/null)
  [ "$GW" != 200 ] && ok "gateway path $path doesn't reach the REST API ($GW)" || bad "gateway path $path gave 200"
done

echo "ALL PASS ($PASS checks)"
