#!/bin/sh
# Builds the tagged release on this computer and publishes it: the image for both architectures and the programs on
# GitHub. After scripts/check.sh and the push of the tag. One architecture at a time: two at once need more memory than
# Docker has on a laptop.
set -eu
cd "$(dirname "$0")/.."
version=v$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
image=ghcr.io/lazlanrafar/temuku
if [ "$(git describe --exact-match --tags 2>/dev/null)" != "$version" ] || [ -n "$(git status --porcelain)" ]; then
  echo "This needs a clean checkout of the tag $version." >&2
  exit 1
fi
dist=$(mktemp -d)
trap 'rm -rf "$dist"' EXIT
for arch in amd64 arm64; do
  docker buildx build --platform "linux/$arch" --provenance=false --load -t "$image:$version-$arch" .
  id=$(docker create --platform "linux/$arch" "$image:$version-$arch")
  docker cp "$id:/agents/." "$dist/"
  docker cp "$id:/temuku-hub" "$dist/temuku-hub-linux-$arch"
  docker rm "$id" >/dev/null
  (cd "$dist" && shasum -a 256 "temuku-hub-linux-$arch" >"temuku-hub-linux-$arch.sha256" && shasum -a 256 -c ./*"-linux-$arch.sha256")
done
cp install/hub.sh "$dist/install-hub.sh"
for arch in amd64 arm64; do docker push "$image:$version-$arch"; done
docker buildx imagetools create -t "$image:$version" "$image:$version-amd64" "$image:$version-arm64"
gh release create "$version" "$dist"/* --verify-tag --generate-notes -R lazlanrafar/temuku
# Last, so that nobody gets an image whose programs are not there yet.
docker buildx imagetools create -t "$image:latest" "$image:$version"
