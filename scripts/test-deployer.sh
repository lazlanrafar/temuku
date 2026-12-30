#!/bin/sh
# Proves the rules of docs/architecture/deployer.md with a real Docker and a real Traefik, in a container of its own.
# Everything it makes is named temuku-deployer-test and is removed at the end. ONLY=load,crash runs a part (also backup, restore, archive, postgres
# and network), HOGS=12 keeps the processor busy meanwhile, like a slow server.
set -eu
cd "$(dirname "$0")/.."

NAME=temuku-deployer-test
work=$(mktemp -d)
cleanup() {
	docker rm -fv $NAME >/dev/null 2>&1 || true
	[ "${KEEP_CACHE:-}" ] || docker volume rm $NAME >/dev/null 2>&1 || true
	rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
docker rm -fv $NAME >/dev/null 2>&1 || true

echo "==> building"
docker run --rm --name $NAME -v "$PWD:/src:ro" -v $NAME:/build -v "$work:/out" -w /src -e CARGO_TARGET_DIR=/build/target -e CARGO_HOME=/build/cargo rust:1-alpine sh -ec '
	apk add -q --no-cache musl-dev cmake make perl
	# --features e2e lets TEMUKU_E2E_UPLOADS send backups to the plain HTTP server of the test; a release has no such way.
	cargo build -q --release --locked -p temuku-deployer --features e2e --bin temuku-deployer --example e2e
	cp /build/target/release/temuku-deployer /build/target/release/examples/e2e /out/'
ls -l "$work"

echo "==> starting Docker in Docker"
# A loop, because the test also restarts this Docker.
docker run -d --privileged --name $NAME -e DOCKER_TLS_CERTDIR= -e ONLY="${ONLY:-}" -e HOGS="${HOGS:-}" -v $NAME:/cache docker:29-dind \
	sh -c 'while :; do dockerd-entrypoint.sh dockerd >>/var/log/docker.log 2>&1; sleep 1; done' >/dev/null
i=0
until docker exec $NAME docker info >/dev/null 2>&1; do
	i=$((i + 1))
	[ $i -lt 60 ] || { docker exec $NAME tail /var/log/docker.log; exit 1; }
	sleep 1
done
docker exec $NAME mkdir /t
docker cp -q "$work/." $NAME:/t
# With KEEP_CACHE=1 the next run takes the images and the build from the volume.
docker exec $NAME sh -ec 'for i in traefik:v3.8 registry:2 postgres:18-alpine redis:8-alpine; do
	f=/cache/${i%:*}.tar
	[ -s $f ] && docker load -qi $f || { timeout 300 docker pull -q $i; docker save -o $f $i; }
done' >/dev/null

echo "==> testing"
if ! docker exec $NAME /t/e2e inside; then
	echo "==> the log of the deployer"
	docker exec $NAME tail -60 /tmp/deployer.log || true
	docker exec $NAME docker logs coolify-proxy 2>&1 | grep -E ' (ERR|WRN) |Error|error=' | tail -40 || true
	exit 1
fi
