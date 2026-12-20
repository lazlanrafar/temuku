#!/bin/sh
# A small server in a container, to try deploys without touching this computer's own containers:
# Docker, Traefik, a registry with the sample app "acme/shop" (v1, v2 and "broken"), a Postgres, and Pebble, a stand-in
# for Let's Encrypt. An app answers on https://NAME.localhost, with a certificate that browsers do not know. Ports 80 and
# 443 of this computer must be free, or set TEMUKU_PLAYGROUND_HTTP and TEMUKU_PLAYGROUND_HTTPS (redirects then lose the port).
# Remove everything with: scripts/playground.sh down
#
#   scripts/playground.sh up                                      start it
#   scripts/playground.sh connect HUB AGENT_TOKEN DEPLOYER_TOKEN  run the agent and the deployer in it
#   scripts/playground.sh trust [NAME...]                         certificates from mkcert, which this Mac can trust
set -eu
NAME=temuku-playground
IMAGE=${TEMUKU_IMAGE:-temuku:local}
usage() {
	sed -n '2,10s/^# \{0,1\}//p' "$0"
	exit 1
}
in_it() { docker exec -i "$NAME" sh -eu; }

up() {
	docker start $NAME >/dev/null 2>&1 || docker run -d --privileged --name $NAME --hostname playground -e DOCKER_TLS_CERTDIR= -v $NAME:/var/lib/docker \
		-p "127.0.0.1:${TEMUKU_PLAYGROUND_HTTP:-80}:80" -p "127.0.0.1:${TEMUKU_PLAYGROUND_HTTPS:-443}:443" docker:29-dind >/dev/null
	i=0
	until docker exec $NAME docker info >/dev/null 2>&1; do
		i=$((i + 1))
		[ $i -lt 60 ] || { docker logs --tail 20 $NAME; exit 1; }
		sleep 1
	done
	in_it <<-'IN'
		mkdir -p /routes /app/www/cgi-bin /pebble
		docker network inspect coolify >/dev/null 2>&1 || docker network create coolify >/dev/null
		run() { docker rm -f "$1" >/dev/null 2>&1 || true; n=$1; shift; docker run -d -q --restart always --name "$n" "$@" >/dev/null; }
		run registry -p 127.0.0.1:5000:5000 registry:2
		# Pebble signs every request without checking it, so a name needs no DNS record here.
		run pebble --network coolify -e PEBBLE_VA_ALWAYS_VALID=1 -e PEBBLE_VA_NOSLEEP=1 ghcr.io/letsencrypt/pebble:2.9.0
		docker cp -q pebble:/test/certs/pebble.minica.pem /pebble/
		run traefik --network coolify -p 80:80 -p 443:443 -v /routes:/routes -v /pebble:/pebble:ro -e LEGO_CA_CERTIFICATES=/pebble/pebble.minica.pem \
			traefik:v3.6 --ping=true --entrypoints.http.address=:80 --entrypoints.https.address=:443 \
			--providers.file.directory=/routes --providers.file.watch=true \
			--certificatesresolvers.le.acme.caserver=https://pebble:14000/dir --certificatesresolvers.le.acme.email=admin@example.com \
			--certificatesresolvers.le.acme.storage=/tmp/acme.json --certificatesresolvers.le.acme.httpchallenge.entrypoint=http
		run demo-postgres --network coolify -e POSTGRES_PASSWORD=playground postgres:18-alpine
		cd /app
		cat >www/cgi-bin/index.cgi <<'CGI'
		#!/bin/sh
		printf 'Content-Type: text/html\r\n\r\n'
		db="No DATABASE_URL"
		[ -z "${DATABASE_URL:-}" ] || db=$(PGCONNECT_TIMEOUT=2 psql "$DATABASE_URL" -Atc "select 'Connected to Postgres ' || current_setting('server_version')" 2>&1 | head -1 | sed 's/[<&]/ /g')
		echo "<!doctype html><meta name=viewport content='width=device-width'><title>shop $VERSION</title>
		<body style='font:18px system-ui;display:grid;place-content:center;height:90vh;margin:0;background:$COLOR;color:#fff'>
		<h1>shop $VERSION</h1><p>$db</p><p>Container $(hostname)</p>"
		CGI
		cat >www/cgi-bin/health <<'CGI'
		#!/bin/sh
		[ "$VERSION" = broken ] && printf 'Status: 500 Broken\r\n'
		printf 'Content-Type: text/plain\r\n\r\n%s\n' "$VERSION"
		CGI
		chmod +x www/cgi-bin/*
		cat >Dockerfile <<'D'
		# It has psql already.
		FROM postgres:18-alpine
		RUN apk add --no-cache busybox-extras
		COPY www /www
		ARG VERSION COLOR
		ENV VERSION=$VERSION COLOR=$COLOR
		STOPSIGNAL SIGKILL
		ENTRYPOINT []
		CMD ["sh", "-c", "echo shop $VERSION listens on 8080; exec httpd -f -v -p 8080 -h /www"]
		D
		for v in v1:#334155 v2:#166534 broken:#991b1b; do
			docker build -q --build-arg "VERSION=${v%:*}" --build-arg "COLOR=${v#*:}" -t "localhost:5000/acme/shop:${v%:*}" . >/dev/null
			docker push -q "localhost:5000/acme/shop:${v%:*}"
		done
	IN
	echo "Ready. Database for the sample app: postgres://postgres:playground@demo-postgres:5432/postgres"
}

connect() {
	[ $# = 3 ] || usage
	# The programs come out of the image of the hub.
	tmp=$(mktemp -d)
	id=$(docker create "$IMAGE")
	docker cp -q "$id:/agents/." "$tmp"
	docker rm "$id" >/dev/null
	arch=$(docker exec $NAME uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
	for p in agent deployer; do
		docker exec $NAME sh -c "pkill temuku-$p; rm -f /usr/local/bin/temuku-$p" || true
		docker cp -q "$tmp/temuku-$p-linux-$arch" "$NAME:/usr/local/bin/temuku-$p"
	done
	rm -rf "$tmp"
	docker exec -d -e TEMUKU_HUB="$1" -e TEMUKU_ALLOW_HTTP=1 -e TEMUKU_TOKEN="$2" $NAME sh -c 'exec temuku-agent >/var/log/agent.log 2>&1'
	docker exec -d -e TEMUKU_HUB="$1" -e TEMUKU_ALLOW_HTTP=1 -e TEMUKU_TOKEN="$3" -e TEMUKU_IMAGES="${TEMUKU_PLAYGROUND_IMAGES:-localhost:5000/acme/*,docker.io/library/postgres,docker.io/library/redis}" \
		-e TEMUKU_ROUTES=/routes -e TEMUKU_NETWORK=coolify -e TEMUKU_ENTRYPOINTS=http,https -e TEMUKU_CERT_RESOLVER=le \
		-e TEMUKU_PROXY=http://127.0.0.1:80,https://127.0.0.1:443 \
		$NAME sh -c 'exec temuku-deployer >/var/log/deployer.log 2>&1'
	sleep 2
	docker exec $NAME tail -n 3 /var/log/agent.log /var/log/deployer.log
}

# Traefik asks Pebble only for names that no certificate of its own holds yet.
trust() {
	tmp=$(mktemp -d)
	set -- shop "$@"
	mkcert -cert-file "$tmp/local.pem" -key-file "$tmp/local.key" $(printf '%s.localhost ' "$@") >/dev/null 2>&1
	docker cp -q "$tmp/." "$NAME:/pebble/"
	rm -rf "$tmp"
	in_it <<-'IN'
		printf 'tls:\n  certificates:\n    - certFile: /pebble/local.pem\n      keyFile: /pebble/local.key\n' >/routes/playground-tls.yml
		docker exec traefik rm -f /tmp/acme.json
		docker restart traefik >/dev/null
	IN
	echo "Trusted where mkcert is: $(printf '%s.localhost ' "$@")"
}

case ${1:-} in
up) up ;;
connect) shift; connect "$@" ;;
trust) shift; trust "$@" ;;
down) docker rm -fv $NAME; docker volume rm $NAME ;;
*) usage ;;
esac
