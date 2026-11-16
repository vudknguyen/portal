#!/bin/sh
# Cargo runner: Virtualization.framework refuses to run without the
# com.apple.security.virtualization entitlement, so ad-hoc sign before exec.
set -e
bin="$1"; shift
codesign --force --sign - --entitlements "$(dirname "$0")/../portal.entitlements" "$bin" 2>/dev/null
exec "$bin" "$@"
