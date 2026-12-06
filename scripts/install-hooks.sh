#!/usr/bin/env bash
# Point this checkout at the repository-managed Git hooks.
set -euo pipefail
cd "$(dirname "$0")/.."
git config core.hooksPath .githooks
echo "installed hooks from .githooks"
