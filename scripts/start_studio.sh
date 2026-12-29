#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
exec "$(dirname "${BASH_SOURCE[0]}")/studio_binary.sh" serve \
    --host "${HOST:-127.0.0.1}" --port "${PORT:-8080}" "$@"
