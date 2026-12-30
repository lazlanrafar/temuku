#!/bin/sh
# Temuku deployer installer. Run it again to update; it keeps the saved settings.
#   (echo temuku_token=tmr_...; curl -fsSL https://HUB/install-deployer.sh) | sudo sh -s -- --hub https://HUB --images ghcr.io/acme/*
#   ... | sudo sh -s -- --uninstall
# It can start containers on this server, so it has the power of root here. --images limits what it starts.
set -eu
umask 077

BIN=/usr/local/bin/temuku-deployer
CONF=/etc/temuku/deployer.env
UNIT=/etc/systemd/system/temuku-deployer.service
STATE=/var/lib/temuku-deployer
TRAEFIK=/etc/temuku/traefik
TRAEFIK_IMAGE=traefik:v3.8

die() { echo "temuku: $*" >&2; exit 1; }
saved() { [ ! -f "$CONF" ] || sed -n "s/^TEMUKU_$1=//p" "$CONF"; }

# The last value of a Traefik flag, whatever its case: --providers.file.directory=/x
flag() {
  docker inspect -f '{{range .Config.Entrypoint}}{{println .}}{{end}}{{range .Config.Cmd}}{{println .}}{{end}}' "$traefik" |
    awk -v want="--$1=" 'index(tolower($0), want) == 1 { v = substr($0, length(want) + 1) } END { print v }'
}

# Where the deployer reads the metrics of the Traefik that runs here. Nothing when it has none, or none that this server reaches.
find_metrics() {
  docker inspect -f '{{range .Config.Entrypoint}}{{println .}}{{end}}{{range .Config.Cmd}}{{println .}}{{end}}' "$traefik" |
    grep -iE '^--metrics\.prometheus(=|\.|$)' | grep -qviE '^--metrics\.prometheus=false$' || return 0
  point=$(flag metrics.prometheus.entrypoint)
  point=$(echo "${point:-traefik}" | tr '[:upper:]' '[:lower:]')
  port=$(flag "entrypoints.$point.address")
  port=${port:-:8080}
  port=${port##*:}
  port=${port%/tcp}
  if [ "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$traefik")" = host ]; then
    at=127.0.0.1:$port
  else
    at=$(docker port "$traefik" "$port/tcp" 2>/dev/null | head -n1)
    case "$at" in
      '') return 0 ;;
      127.*) ;;
      *)
        echo "temuku: warning: Traefik shows its metrics on $at, maybe also to the internet. Publish that port on 127.0.0.1 only" >&2
        at=$(echo "$at" | sed -E 's/^(0\.0\.0\.0|\[::\]):/127.0.0.1:/') ;;
    esac
  fi
  # A Traefik that just started needs a moment. One that asks for a password gives nothing.
  for _ in 1 2 3 4 5 6; do
    if curl -fsS -m 5 "http://$at/metrics" 2>/dev/null | grep '^traefik_' >/dev/null; then
      echo "http://$at/metrics"
      return 0
    fi
    sleep 1
  done
}

flag_names() {
  docker inspect -f '{{range .Config.Entrypoint}}{{println .}}{{end}}{{range .Config.Cmd}}{{println .}}{{end}}' "$traefik" | sed -nE "s/$1/\\1/p" | sort -u
}

find_traefik() {
  traefik=''
  for id in $(docker ps -q); do
    case "$(docker inspect -f '{{.Config.Image}} {{join .Config.Entrypoint " "}} {{join .Config.Cmd " "}}' "$id")" in
      *traefik*--entrypoints.*|*traefik*--entryPoints.*|*traefik*--providers.*)
        # The one on the web ports, when there are several.
        if docker port "$id" | grep -qE ':(80|443)$' || [ "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$id")" = host ]; then traefik=$id; fi ;;
    esac
  done
}

# Reads what we need from the Traefik that runs here. What an option or the saved file says wins.
read_traefik() {
  name=$(docker inspect -f '{{.Name}}' "$traefik")
  name=${name#/}
  if [ -z "$routes" ]; then
    inside=$(flag providers.file.directory)
    [ -n "$inside" ] || die "the Traefik in $name watches no folder. Give it --providers.file.directory and --providers.file.watch=true, or pass --routes"
    inside=${inside%/}
    # The folder on the server behind it, through the longest mount that holds it.
    routes=$(docker inspect -f '{{range .Mounts}}{{if eq .Type "bind"}}{{println .Destination .Source}}{{end}}{{end}}' "$traefik" |
      awk -v p="$inside" 'NF == 2 { d = $1; sub(/\/$/, "", d); if ((p == d || index(p, d "/") == 1) && length(d) >= n) { n = length(d); r = $2 substr(p, length(d) + 1) } } END { print r }')
    [ -n "$routes" ] || die "the folder $inside of $name is not a folder of this server. Pass it with --routes"
  fi
  if [ -z "$network" ]; then
    networks=$(docker inspect -f '{{range $n, $_ := .NetworkSettings.Networks}}{{println $n}}{{end}}' "$traefik" | grep -vxE 'bridge|host|none|temuku-net-.*|' || true)
    case "$networks" in
      '') die "$name is on no network of its own. Connect it to one, then pass --network" ;;
      *"
"*) if echo "$networks" | grep -qx coolify; then network=coolify; else die "$name is on several networks, choose one with --network: $(echo "$networks" | tr '\n' ' ')"; fi ;;
      *) network=$networks ;;
    esac
  fi
  if [ -z "$entrypoints" ]; then
    http='' https=''
    for e in $(flag_names '^--[eE]ntry[pP]oints\.([A-Za-z0-9_-]+)\.[aA]ddress=.*'); do
      case "$(flag "entrypoints.$(echo "$e" | tr '[:upper:]' '[:lower:]').address")" in
        *:80|*:80/tcp) http=$e ;;
        *:443|*:443/tcp) https=$e ;;
      esac
    done
    if [ -z "$http" ] || [ -z "$https" ]; then die "$name has no entrypoints on the ports 80 and 443. Name them with --entrypoints http,https"; fi
    entrypoints=$http,$https
  fi
  if [ -z "$resolver" ]; then
    resolver=$(flag_names '^--certificates[rR]esolvers\.([A-Za-z0-9_-]+)\.acme\.(http|tls)[cC]hallenge.*' | head -n1)
  fi
  if [ -z "$wildcard" ]; then
    wildcard=$(flag_names '^--certificates[rR]esolvers\.([A-Za-z0-9_-]+)\.acme\.dns[cC]hallenge.*' | head -n1)
  fi
  echo "temuku: using the Traefik in $name"
}

start_traefik() {
  if ss -Hltn 2>/dev/null | awk '{ print $4 }' | grep -qE ':(80|443)$'; then
    die "something uses the ports 80 or 443, and no Traefik in Docker with its settings on the command line was found. If it is a Traefik with a settings file, pass --routes, --network and --entrypoints. If not, stop it or put Traefik in front of it"
  fi
  if docker inspect temuku-proxy >/dev/null 2>&1; then die "there is a stopped container temuku-proxy. Start it, then run this again"; fi
  echo "temuku: no Traefik found, starting one"
  mkdir -p "$TRAEFIK/dynamic"
  docker network inspect temuku >/dev/null 2>&1 || docker network create temuku >/dev/null
  # Metrics are extra: another program on that port must not stop the install.
  set -- -p 127.0.0.1:8082:8082
  if ss -Hltn 2>/dev/null | awk '{ print $4 }' | grep -qE ':8082$'; then set --; fi
  # Without the Docker socket: every route comes from the deployer's files. The metrics are on the entrypoint `traefik`,
  # which no route gets unless it names it, and only this server and the apps on the network reach them. Counted per router:
  # per service every retry of a request would count too.
  docker run -d --name temuku-proxy --restart unless-stopped --network temuku -p 80:80 -p 443:443 -p 443:443/udp "$@" \
    --security-opt no-new-privileges --cap-drop ALL --cap-add NET_BIND_SERVICE --log-opt max-size=10m --log-opt max-file=3 \
    -v "$TRAEFIK:/traefik" "$TRAEFIK_IMAGE" \
    --entrypoints.http.address=:80 --entrypoints.https.address=:443 --entrypoints.https.http3 \
    --entrypoints.traefik.address=:8082 --metrics.prometheus=true --metrics.prometheus.entrypoint=traefik \
    --metrics.prometheus.addrouterslabels=true --metrics.prometheus.addserviceslabels=false --metrics.prometheus.addentrypointslabels=false \
    --metrics.prometheus.buckets=0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10 \
    --providers.file.directory=/traefik/dynamic --providers.file.watch=true \
    --certificatesresolvers.letsencrypt.acme.httpchallenge=true --certificatesresolvers.letsencrypt.acme.httpchallenge.entrypoint=http \
    --certificatesresolvers.letsencrypt.acme.storage=/traefik/acme.json --global.sendanonymoususage=false --global.checknewversion=false >/dev/null || {
    # What is left of it would be in the way of the next try.
    docker rm -f temuku-proxy >/dev/null 2>&1 || true
    die "Traefik did not start"
  }
  traefik=temuku-proxy
}

main() {
  hub='' token=${temuku_token:-} images='' routes='' network='' entrypoints='' resolver='' wildcard='' uninstall='' allow_http=''
  while [ $# -gt 0 ]; do
    case "$1" in
      --allow-http) allow_http=1; shift; continue ;;
      --uninstall) uninstall=1; shift; continue ;;
      --hub|--token|--images|--routes|--network|--entrypoints|--cert-resolver|--wildcard-resolver) [ $# -ge 2 ] || die "$1 needs a value" ;;
      *) die "unknown option $1" ;;
    esac
    case "$1" in
      --hub) hub=${2%/} ;;
      --token) token=$2 ;;
      --images) images=$2 ;;
      --routes) routes=${2%/} ;;
      --network) network=$2 ;;
      --entrypoints) entrypoints=$2 ;;
      --cert-resolver) resolver=$2 ;;
      --wildcard-resolver) wildcard=$2 ;;
    esac
    shift 2
  done

  [ "$(id -u)" = 0 ] || die "run this as root (use sudo)"
  command -v systemctl >/dev/null || die "systemd is required"

  if [ -n "$uninstall" ]; then
    systemctl disable --now temuku-deployer 2>/dev/null || true
    rm -f "$UNIT" "$BIN" "$CONF"
    systemctl daemon-reload
    echo "temuku: deployer removed. The apps keep running, with their routes and volumes:"
    docker ps --filter label=temuku.managed=true --format '  {{.Names}}' 2>/dev/null || true
    echo "temuku: $STATE is kept as well, a new install goes on with it. Remove an app in the hub before this, or with docker rm."
    return
  fi

  command -v docker >/dev/null || die "Docker is required"
  docker version -f '{{.Server.APIVersion}}' >/dev/null 2>&1 || die "Docker does not answer"
  api=$(docker version -f '{{.Server.APIVersion}}')
  case "$api" in
    1.4[4-9]|1.[5-9][0-9]|1.[1-9][0-9][0-9]|[2-9]*) ;;
    *) die "Docker is too old (API $api). Version 25 or newer is required" ;;
  esac

  [ -n "$hub" ] || hub=$(saved HUB)
  [ -n "$token" ] || token=$(saved TOKEN)
  [ -n "$images" ] || images=$(saved IMAGES)
  [ -n "$allow_http" ] || allow_http=$(saved ALLOW_HTTP)
  [ -n "$routes" ] || routes=$(saved ROUTES)
  [ -n "$network" ] || network=$(saved NETWORK)
  [ -n "$entrypoints" ] || entrypoints=$(saved ENTRYPOINTS)
  [ -n "$resolver" ] || resolver=$(saved CERT_RESOLVER)
  [ -n "$wildcard" ] || wildcard=$(saved WILDCARD_RESOLVER)
  proxy=$(saved PROXY)
  cleanup=$(saved CLEANUP)

  if [ -z "$hub" ] || [ -z "$token" ]; then die "the address or the token is missing. Copy the whole command from the hub"; fi
  [ -n "$images" ] || die "--images is required: what may run here, like ghcr.io/acme/shop or ghcr.io/acme/* for everything of one owner"
  case "$token" in *[!A-Za-z0-9_-]*) die "the token has unexpected characters" ;; esac
  case "$images" in *[!a-z0-9:/.,*_-]*) die "--images has unexpected characters. Separate images with commas, without spaces" ;; esac
  case "$hub" in
    *[!A-Za-z0-9:/._-]*) die "the hub address has unexpected characters" ;;
    https://*) ;;
    http://*) [ "$allow_http" = 1 ] || die "the hub must use https (or pass --allow-http for a trusted network)" ;;
    *) die "the hub must start with https://" ;;
  esac

  case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) die "$(uname -m) is not supported, only amd64 and arm64" ;;
  esac

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  file=temuku-deployer-linux-$arch
  curl -fsSL "$hub/download/$file" -o "$tmp/deployer" || die "could not download the deployer from $hub"
  want=$(curl -fsSL "$hub/download/$file.sha256" | cut -d' ' -f1) || die "could not download the checksum"
  got=$(sha256sum "$tmp/deployer" | cut -d' ' -f1)
  if [ -z "$want" ] || [ "$want" != "$got" ]; then die "the download does not match its checksum"; fi
  chmod 755 "$tmp/deployer"
  "$tmp/deployer" --version >/dev/null || die "the deployer does not run on this machine"

  find_traefik
  if [ -z "$routes" ] || [ -z "$network" ] || [ -z "$entrypoints" ]; then
    [ -n "$traefik" ] || start_traefik
    read_traefik
  fi
  # Joins the network of every isolated project. A name set by hand stays while there is such a container.
  proxy_name=$(saved TRAEFIK)
  if [ -z "$proxy_name" ] || ! docker inspect "$proxy_name" >/dev/null 2>&1; then
    proxy_name=''
    [ -z "$traefik" ] || proxy_name=$(docker inspect -f '{{.Name}}' "$traefik")
    proxy_name=${proxy_name#/}
  fi
  # Looked up at every run, so that metrics that were switched on later are found. An address set by hand stays.
  metrics=''
  [ -z "$traefik" ] || metrics=$(find_metrics)
  [ -n "$metrics" ] || metrics=$(saved METRICS)
  for value in "$routes" "$network" "$entrypoints" "$resolver" "$wildcard"; do
    case "$value" in *[!A-Za-z0-9/.,_-]*) die "unexpected characters in $value" ;; esac
  done
  [ -d "$routes" ] || die "the folder $routes does not exist"
  # The deployer writes beside it, and may not write in / itself.
  case "$routes" in /*/*) ;; *) die "the folder $routes is directly below /. Traefik has to watch one like /srv/traefik/dynamic" ;; esac

  # Mode 0700 for the state, from the mask above.
  mkdir -p /etc/temuku "$STATE"
  { echo "TEMUKU_HUB=$hub"; echo "TEMUKU_TOKEN=$token"
    [ -z "$allow_http" ] || echo "TEMUKU_ALLOW_HTTP=1"
    echo "TEMUKU_IMAGES=$images"
    echo "TEMUKU_ROUTES=$routes"; echo "TEMUKU_NETWORK=$network"; echo "TEMUKU_ENTRYPOINTS=$entrypoints"
    [ -z "$resolver" ] || echo "TEMUKU_CERT_RESOLVER=$resolver"
    [ -z "$wildcard" ] || echo "TEMUKU_WILDCARD_RESOLVER=$wildcard"
    [ -z "$proxy" ] || echo "TEMUKU_PROXY=$proxy"
    [ -z "$proxy_name" ] || echo "TEMUKU_TRAEFIK=$proxy_name"
    [ -z "$metrics" ] || echo "TEMUKU_METRICS=$metrics"
    [ -z "$cleanup" ] || echo "TEMUKU_CLEANUP=$cleanup"
  } > "$tmp/env"
  install -m 600 "$tmp/env" "$CONF"
  install -m 755 "$tmp/deployer" "$BIN"

  # Whoever may use the Docker socket is root on the server. The sandbox only keeps a mistake in this program small:
  # it writes to its own state and beside the routes, nowhere else.
  cat > "$UNIT" <<U
[Unit]
Description=Temuku deployer
After=network-online.target docker.service
Wants=network-online.target

[Service]
EnvironmentFile=$CONF
ExecStart=$BIN
# An app that stands still for its backup goes on, also when the deployer is not started again.
ExecStopPost=$BIN unpause
Restart=always
RestartSec=5
MemoryMax=128M
TasksMax=128
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$STATE ${routes%/*}
ProtectHome=read-only
PrivateTmp=yes
PrivateDevices=yes
ProtectClock=yes
ProtectHostname=yes
ProtectKernelLogs=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
CapabilityBoundingSet=CAP_DAC_OVERRIDE
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX

[Install]
WantedBy=multi-user.target
U
  chmod 644 "$UNIT"
  systemctl daemon-reload
  systemctl enable -q temuku-deployer
  # A deploy that is running is finished or undone by the new version.
  systemctl restart temuku-deployer || true
  sleep 2
  if ! systemctl is-active -q temuku-deployer; then
    journalctl -u temuku-deployer -n 2 --no-pager -o cat >&2 || true
    die "the deployer did not start, see: journalctl -u temuku-deployer"
  fi
  echo "temuku: deployer installed. It may run: $images"
  echo "temuku: routes go to $routes, on the network $network${resolver:+, certificates from $resolver}"
  if [ -n "$metrics" ]; then echo "temuku: requests per app are counted from $metrics"; else echo "temuku: the Traefik here gives no metrics, so requests per app are not counted"; fi
  echo "temuku: for a private registry run: docker login ghcr.io"
}

main "$@"
