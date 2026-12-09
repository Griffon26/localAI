#!/bin/bash
set -euo pipefail

cd out

[ -f "selected-model.sh" ] || { echo "Run select-model.sh first" >&2; exit -1; }

source "selected-model.sh"

for url in ${MODEL_URLS}; do
  wget "${url}"
done

