#!/bin/sh
# Runs install/agent.sh and install/deployer.sh the way a person does, with the commands the hub hands out, on a
# Debian with systemd and Docker, beside a Traefik set up like the proxy of Coolify. Then it deploys an app, runs
# the installers again, reboots the server and uninstalls. Everything is named temuku-installer-test and is
# removed at the end. TEMUKU_IMAGE picks the hub image (temuku:local), which holds the installers and programs.
set -eu
cd "$(dirname "$0")/.."

NAME=temuku-installer-test
HUB=temuku-installer-hub
PORT=18091
IMAGE=${TEMUKU_IMAGE:-temuku:local}
work=$(mktemp -d)
cleanup() {
	docker rm -fv $NAME $HUB >/dev/null 2>&1 || true
	docker volume rm $NAME $HUB >/dev/null 2>&1 || true
}
# TEMUKU_KEEP=1 leaves the containers of a failed run for a look inside.
trap 'status=$?; [ $status -ne 0 ] && [ -n "${TEMUKU_KEEP:-}" ] || cleanup; rm -rf "$work"' EXIT
trap 'exit 1' INT TERM
cleanup

ok() { echo "ok  $1"; }
fail() {
	echo "FAIL $1" >&2
	docker exec $NAME sh -c 'journalctl -u temuku-agent -u temuku-deployer --no-pager -n 30' 2>/dev/null >&2 || true
	exit 1
}
in_it() { docker exec -i $NAME sh -eu; }
api() {
	m=$1 p=$2
	shift 2
	curl -sS --fail-with-body -b "$work/jar" -c "$work/jar" -X "$m" -H 'Content-Type: application/json' "http://127.0.0.1:$PORT$p" "$@"
}
# Waits up to $1 seconds for a command to succeed.
until_ok() {
	n=$1
	shift
	while ! "$@" >/dev/null 2>&1; do
		n=$((n - 1))
		[ $n -gt 0 ] || return 1
		sleep 1
	done
}
web() { docker exec $NAME curl -s -o /dev/null -w '%{http_code}' "$@"; }
served() { [ "$(web -H "Host: $1" http://127.0.0.1/)" = "$2" ]; }
served_tls() { [ "$(web -k --resolve "$1:443:127.0.0.1" "https://$1/")" = 200 ]; }
active() { docker exec $NAME systemctl is-active -q temuku-agent temuku-deployer; }
online() { [ "$(api GET /api/servers/"$id" | jq -r .server.status)" = online ]; }
connected() { [ "$(api GET /api/servers/"$id"/deploy | jq -r .deployer.connected)" = true ]; }

echo "==> a hub of its own"
docker run -d -q --name $HUB -p 127.0.0.1:$PORT:8090 -v $HUB:/data -e TEMUKU_PUBLIC_URL=http://host.docker.internal:$PORT \
	-e TEMUKU_AGENT_DIR=/agents "$IMAGE" >/dev/null
until_ok 30 curl -sf "http://127.0.0.1:$PORT/api/me" || fail "the hub does not start"
pw=$(head -c 24 /dev/urandom | base64 | tr -d '/+=')
code=$(docker logs $HUB 2>&1 | sed -n 's/.*Setup code for the first account: \([A-Z0-9]*\).*/\1/p' | head -n 1)
api POST /api/setup -d "{\"code\":\"$code\",\"username\":\"admin\",\"password\":\"$pw\"}" >/dev/null
api POST /api/login -d "{\"login\":\"admin\",\"password\":\"$pw\"}" >/dev/null
api POST /api/servers -d '{"name":"vps-test"}' >"$work/server.json"
id=$(jq -r .server.id "$work/server.json")
# Tokens stay in files and never reach the output.
jq -r .install_command "$work/server.json" >"$work/agent"
api POST "/api/servers/$id/deployer" | jq -r .install_command >"$work/deployer"
ok "the hub hands out both install commands"

echo "==> a Debian server with systemd and Docker"
docker build -q -t $NAME:debian - >/dev/null <<-'D'
	FROM debian:13
	RUN apt-get update -qq && apt-get install -qq -y --no-install-recommends systemd systemd-sysv docker.io docker-cli curl ca-certificates sudo iproute2 >/dev/null \
		&& rm -rf /var/lib/apt/lists/*
	STOPSIGNAL SIGRTMIN+3
	CMD ["/sbin/init"]
D
docker run -d -q --privileged --cgroupns=host --name $NAME --hostname vps-test -v /sys/fs/cgroup:/sys/fs/cgroup:rw -v $NAME:/var/lib/docker \
	--tmpfs /run --tmpfs /run/lock --add-host host.docker.internal:host-gateway $NAME:debian >/dev/null
until_ok 60 docker exec $NAME docker info || fail "Docker does not start"
in_it <<-'IN' >/dev/null
	mkdir -p /data/coolify/proxy/dynamic
	# A file of Coolify itself, which must stay as it is.
	printf 'http:\n  routers:\n    panel:\n      rule: Host(`panel.test`)\n      entryPoints: [http]\n      service: noop@internal\n' >/data/coolify/proxy/dynamic/coolify.yaml
	docker network create coolify
	docker run -d -q --restart always --name registry -p 127.0.0.1:5000:5000 registry:2
	docker run -d -q --restart unless-stopped --name coolify-proxy --network coolify -p 80:80 -p 443:443 -p 127.0.0.1:9100:8082 \
		-v /var/run/docker.sock:/var/run/docker.sock:ro -v /data/coolify/proxy:/traefik traefik:v3.8 --ping=true --ping.entrypoint=http \
		--metrics.prometheus=true --metrics.prometheus.entryPoint=metrics --entryPoints.metrics.address=:8082 \
		--entrypoints.http.address=:80 --entrypoints.https.address=:443 --providers.file.directory=/traefik/dynamic/ --providers.file.watch=true \
		--certificatesresolvers.letsencrypt.acme.httpchallenge=true --certificatesresolvers.letsencrypt.acme.httpchallenge.entrypoint=http \
		--certificatesresolvers.letsencrypt.acme.storage=/traefik/acme.json --certificatesresolvers.letsencrypt.acme.caserver=http://127.0.0.1:9/ \
		--providers.docker=true --providers.docker.exposedbydefault=false
	# An app of Coolify, routed by labels.
	docker run -d -q --restart unless-stopped --name web-1 --network coolify -l traefik.enable=true -l 'traefik.http.routers.w.rule=Host(`label.test`)' \
		-l traefik.http.routers.w.entrypoints=http -l traefik.http.services.w.loadbalancer.server.port=80 traefik/whoami
	until curl -sf http://127.0.0.1:5000/v2/; do sleep 1; done
	for tag in v1 v2; do docker tag traefik/whoami localhost:5000/acme/who:$tag; docker push -q localhost:5000/acme/who:$tag; done
IN
until_ok 30 served label.test 200 || fail "the app of Coolify does not answer"
coolify=$(docker exec $NAME sha256sum /data/coolify/proxy/dynamic/coolify.yaml)
ok "Traefik and an app of Coolify run"

echo "==> the installers, as the hub hands them out"
docker exec -i $NAME sh -c "$(cat "$work/agent") --allow-http" >"$work/agent.log" 2>&1 || { cat "$work/agent.log" >&2; fail "the agent installer"; }
until_ok 40 online || fail "the server is not online"
ok "the agent installer works and the server is online"
docker exec -i $NAME sh -c "$(cat "$work/deployer") --images 'localhost:5000/acme/*' --allow-http" >"$work/deployer.log" 2>&1 ||
	{ cat "$work/deployer.log" >&2; fail "the deployer installer"; }
until_ok 30 connected || fail "the deployer did not connect"
ok "the deployer installer works and the deployer is connected"
docker exec $NAME grep -qx 'TEMUKU_ROUTES=/data/coolify/proxy/dynamic' /etc/temuku/deployer.env || fail "the route folder of Coolify was not found"
docker exec $NAME grep -qx 'TEMUKU_NETWORK=coolify' /etc/temuku/deployer.env || fail "the network of Coolify was not found"
docker exec $NAME grep -qx 'TEMUKU_METRICS=http://127.0.0.1:9100/metrics' /etc/temuku/deployer.env || fail "the metrics of Coolify's Traefik were not found"
docker exec $NAME grep -qx 'TEMUKU_TRAEFIK=coolify-proxy' /etc/temuku/deployer.env || fail "the name of Coolify's Traefik was not saved"
ok "it found the name, the route folder, the network and the metrics of Coolify's Traefik"
[ -z "$(docker exec $NAME ss -Hltnp | grep temuku || true)" ] || fail "a Temuku program listens on a port"
ok "neither program listens on a port"
[ "$(docker exec $NAME stat -c %a /etc/temuku/agent.env /etc/temuku/deployer.env | sort -u)" = 600 ] || fail "a settings file can be read by others"
ok "the settings files with the tokens are readable by root only"

echo "==> a deploy"
project=$(api POST /api/projects -d "{\"server_id\":\"$id\",\"name\":\"trial\"}" | jq -r .id)
app=$(api POST "/api/projects/$project/apps" -d '{"name":"who","image":"localhost:5000/acme/who","port":80,"domains":["who.test"]}' | jq -r .id)
deploy() {
	job=$(api POST "/api/deploy/apps/$app/deploys" -d "{\"tag\":\"$1\"}" | jq -r .id)
	until_ok 90 sh -c "[ \"\$(curl -s -b '$work/jar' http://127.0.0.1:$PORT/api/deploy/apps/$app | jq -r '.latest | select(.id == \"$job\") | .status')\" = succeeded ]" ||
		fail "the deploy of $1: $(api GET "/api/deploy/apps/$app" | jq -c .latest)"
}
deploy v1
until_ok 20 served_tls who.test || fail "who.test does not answer on https"
served who.test 301 || fail "http does not lead to https"
ok "the app serves on https, and http leads there"
served label.test 200 || fail "the app of Coolify stopped answering"
[ "$(docker exec $NAME sha256sum /data/coolify/proxy/dynamic/coolify.yaml)" = "$coolify" ] || fail "the file of Coolify changed"
ok "the app of Coolify and its file are untouched"

echo "==> the installers again, as an update"
docker exec -i $NAME sh -c "$(cat "$work/agent") --allow-http" >/dev/null 2>&1 || fail "the agent installer the second time"
docker exec -i $NAME sh -c "$(cat "$work/deployer") --images 'localhost:5000/acme/*' --allow-http" >/dev/null 2>&1 || fail "the deployer installer the second time"
until_ok 30 connected || fail "the deployer did not come back after the update"
active && served_tls who.test || fail "something stopped after the update"
ok "running them again keeps the settings and the app"

echo "==> a reboot"
docker restart -t 20 $NAME >/dev/null
until_ok 60 active || fail "the programs did not start after the reboot"
until_ok 60 served_tls who.test || fail "the app did not come back after the reboot"
until_ok 30 served label.test 200 || fail "the app of Coolify did not come back"
until_ok 40 connected || fail "the deployer did not connect after the reboot"
until_ok 40 online || fail "the server is not online after the reboot"
deploy v2
ok "after a reboot everything runs, and a deploy works"

echo "==> uninstall"
docker exec -i $NAME sh -c "curl -fsSL http://host.docker.internal:$PORT/install-deployer.sh | sh -s -- --uninstall" >/dev/null 2>&1 || fail "the deployer uninstaller"
docker exec -i $NAME sh -c "curl -fsSL http://host.docker.internal:$PORT/install.sh | sh -s -- --uninstall" >/dev/null 2>&1 || fail "the agent uninstaller"
! docker exec $NAME sh -c 'systemctl cat temuku-agent temuku-deployer' >/dev/null 2>&1 || fail "a service is left"
! docker exec $NAME sh -c 'grep -l . /etc/temuku/*.env' >/dev/null 2>&1 || fail "a file with a token is left"
served_tls who.test && served label.test 200 || fail "an app stopped with the uninstall"
ok "uninstall removes the programs and their tokens, the apps keep running"

echo "==> a server without a Traefik"
docker exec $NAME docker rm -f coolify-proxy >/dev/null
api POST "/api/servers/$id/deployer" | jq -r .install_command >"$work/deployer"
docker exec -i $NAME sh -c "$(cat "$work/deployer") --images 'localhost:5000/acme/*' --allow-http" >"$work/deployer.log" 2>&1 ||
	{ cat "$work/deployer.log" >&2; fail "the deployer installer with a Traefik of its own"; }
docker exec $NAME grep -qx 'TEMUKU_ROUTES=/etc/temuku/traefik/dynamic' /etc/temuku/deployer.env || fail "the installer did not start its own Traefik"
docker exec $NAME grep -qx 'TEMUKU_TRAEFIK=temuku-proxy' /etc/temuku/deployer.env || fail "the name of the installer's own Traefik was not saved"
docker exec $NAME grep -qx 'TEMUKU_METRICS=http://127.0.0.1:8082/metrics' /etc/temuku/deployer.env || fail "the installer's own Traefik gives no metrics"
[ -z "$(docker exec $NAME ss -Hltn | awk '$4 ~ /:8082$/ && $4 !~ /^127\./')" ] || fail "the metrics can be read from outside"
deploy v1
until_ok 20 served_tls who.test || fail "who.test does not answer through the Traefik of the installer"
ok "the installer starts its own Traefik, whose metrics only this server can read, and a deploy works with it"
echo "All passed."
