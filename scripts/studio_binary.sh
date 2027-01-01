#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -n "${TAICHU_VMM_ROOT:-}" && "$TAICHU_VMM_ROOT" != /* ]]; then
    export TAICHU_VMM_ROOT="$PWD/$TAICHU_VMM_ROOT"
fi
if [[ -n "${TAICHU_STUDIO_BIN:-}" && "$TAICHU_STUDIO_BIN" != /* ]]; then
    export TAICHU_STUDIO_BIN="$PWD/$TAICHU_STUDIO_BIN"
fi
cd "$root"
TAICHU_STUDIO_BIN="$("$root/scripts/resolve_studio.sh")"
export TAICHU_STUDIO_BIN
export PATH="$root/scripts/studio-tools:$PATH"
exec "$TAICHU_STUDIO_BIN" "$@"
