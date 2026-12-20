#!/bin/sh
# Temuku hub installer for a server without Docker. Run it again to update; it keeps the settings and data.
#   curl -fsSL https://github.com/lazlanrafar/temuku/releases/latest/download/install-hub.sh | sudo sh -s -- --url https://temuku.example.com
#   ... | sudo sh -s -- --uninstall   (keeps /var/lib/temuku)
set -eu
umask 077

RELEASES=https://github.com/lazlanrafar/temuku/releases
BIN=/usr/local/bin/temuku-hub
CONF=/etc/temuku/hub.env
DATA=/var/lib/temuku
UNIT=/etc/systemd/system/temuku-hub.service
die() { echo "temuku: $*" >&2; exit 1; }

main() {
  url='' listen='' version='' uninstall=''
  while [ $# -gt 0 ]; do
    case "$1" in
      --url) [ $# -ge 2 ] || die "--url needs a value"; url=${2%/}; shift 2 ;;
      --listen) [ $# -ge 2 ] || die "--listen needs a value"; listen=$2; shift 2 ;;
      --version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
      --uninstall) uninstall=1; shift ;;
      *) die "unknown option $1" ;;
    esac
  done

  [ "$(id -u)" = 0 ] || die "run this as root (use sudo)"
  command -v systemctl >/dev/null || die "systemd is required"

  if [ -n "$uninstall" ]; then
    systemctl disable --now temuku-hub 2>/dev/null || true
    rm -f "$UNIT" "$BIN" "$CONF"
    rmdir /etc/temuku 2>/dev/null || true
    systemctl daemon-reload
    echo "temuku: hub removed. Its data is still in $DATA, delete it yourself if you no longer need it."
    return
  fi

  if [ -f "$CONF" ]; then
    [ -n "$url" ] || url=$(sed -n 's/^TEMUKU_PUBLIC_URL=//p' "$CONF")
    [ -n "$listen" ] || listen=$(sed -n 's/^TEMUKU_LISTEN=//p' "$CONF")
  fi
  listen=${listen:-127.0.0.1:8090}
  case "$url" in
    *[!A-Za-z0-9:/._-]*) die "the address has unexpected characters" ;;
    https://?* | http://localhost*) ;;
    *) die "--url must be the https address of the hub, for example https://temuku.example.com" ;;
  esac
  case "$listen" in *[!A-Za-z0-9:.]* | *: | :*) die "--listen must look like 127.0.0.1:8090" ;; *:*) ;; *) die "--listen must look like 127.0.0.1:8090" ;; esac
  case "$version" in *[!A-Za-z0-9.-]*) die "--version must look like v0.2.0" ;; esac

  case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) die "$(uname -m) is not supported, only amd64 and arm64" ;;
  esac

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  file=temuku-hub-linux-$arch
  if [ -n "$version" ]; then from=$RELEASES/download/$version; else from=$RELEASES/latest/download; fi
  curl -fsSL "$from/$file" -o "$tmp/hub" || die "could not download $from/$file"
  want=$(curl -fsSL "$from/$file.sha256" | cut -d' ' -f1) || die "could not download the checksum"
  got=$(sha256sum "$tmp/hub" | cut -d' ' -f1)
  if [ -z "$want" ] || [ "$want" != "$got" ]; then die "the download does not match its checksum"; fi
  chmod 755 "$tmp/hub"
  "$tmp/hub" --version >/dev/null || die "the hub does not run on this machine"

  id temuku >/dev/null 2>&1 || useradd --system --user-group --no-create-home --home-dir "$DATA" --shell /usr/sbin/nologin temuku
  install -d -m 700 -o temuku -g temuku "$DATA"
  mkdir -p /etc/temuku
  printf 'TEMUKU_PUBLIC_URL=%s\nTEMUKU_LISTEN=%s\nTEMUKU_DATA_DIR=%s\n' "$url" "$listen" "$DATA" > "$tmp/env"
  install -m 600 "$tmp/env" "$CONF"
  install -m 755 "$tmp/hub" "$BIN"

  cat > "$UNIT" <<'U'
[Unit]
Description=Temuku hub
After=network-online.target
Wants=network-online.target

[Service]
User=temuku
Group=temuku
EnvironmentFile=/etc/temuku/hub.env
ExecStart=/usr/local/bin/temuku-hub
Restart=always
RestartSec=5
UMask=0077
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/temuku
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictNamespaces=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
CapabilityBoundingSet=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX

[Install]
WantedBy=multi-user.target
U
  chmod 644 "$UNIT"
  systemctl daemon-reload
  systemctl enable -q temuku-hub
  systemctl restart temuku-hub || true
  tries=0
  until curl -fsS -o /dev/null "http://127.0.0.1:${listen##*:}/healthz" 2>/dev/null; do
    tries=$((tries + 1))
    [ "$tries" -lt 15 ] || die "the hub did not start, see: journalctl -u temuku-hub"
    sleep 1
  done
  echo "temuku: $("$BIN" --version) runs on $listen. Point your https proxy for $url at it."
  # The hub writes it at the start while it has no user; give a fresh hub a moment.
  for _ in 1 2 3; do [ -f "$DATA/setup-code" ] || sleep 1; done
  [ ! -f "$DATA/setup-code" ] || echo "temuku: open the hub and create the admin with the setup code $(cat "$DATA/setup-code"), also in journalctl -u temuku-hub and $DATA/setup-code"
}

main "$@"
