#!/usr/bin/env bash
# Local image build. Downloads the OSM extract once into MAP_DIR and reuses it afterwards.
#   MAP_DIR=/some/folder   where the extract is kept
#   REFRESH=1              download a newer extract
# Render runs the plain Dockerfile, which downloads the extract itself.
set -euo pipefail
cd "$(dirname "$0")/.."

URL="${OSM_PBF_URL:-https://download.openstreetmap.fr/extracts/asia/india/jharkhand-latest.osm.pbf}"
MAP_DIR="${MAP_DIR:-$HOME/.cache/locationd/maps}"
PBF="$MAP_DIR/region.osm.pbf"

mkdir -p "$MAP_DIR"
if [[ ! -s "$PBF" || "${REFRESH:-0}" == 1 ]]; then
  echo "Downloading $URL"
  curl -fL --retry 5 -A locationd-build -o "$PBF.part" "$URL"
  mv "$PBF.part" "$PBF"
else
  echo "Using cached extract $PBF"
fi

exec docker buildx build --load --build-context "mapdata=$MAP_DIR" -t "${IMAGE:-locationd}" "$@" .
