#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -n "${TAICHU_STUDIO_BIN:-}" || -e "$root/out/bin/taichu-studio" ]]; then
    echo "A manual Studio installation takes priority. Automatic rollback is disabled." >&2
    exit 1
fi
exec python3 "$root/scripts/studio_update.py" --rollback
