#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
TAICHU_STUDIO_BIN="$("$root/scripts/resolve_studio.sh")"
export TAICHU_STUDIO_BIN
export PATH="$root/scripts/studio-tools:$PATH"
exec "$TAICHU_STUDIO_BIN" "$@"
