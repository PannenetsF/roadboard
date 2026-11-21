#!/usr/bin/env bash
set -euo pipefail

exec "${PYTHON:-python3}" "$(cd "$(dirname "$0")" && pwd)/acceptance.py" "$@"
