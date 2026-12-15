#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin="${TAICHU_STUDIO_BIN:-$root/out/bin/taichu-studio}"
if [[ -n "${TAICHU_STUDIO_BIN:-}" || -e "$bin" ]]; then
    [[ -f "$bin" && -x "$bin" ]] || { echo "Studio is missing or not executable: $bin" >&2; exit 1; }
    printf '%s\n' "$bin"
    exit 0
fi
exec python3 "$root/scripts/studio_update.py"
