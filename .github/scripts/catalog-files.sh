#!/usr/bin/env bash
# Orca's plugin catalog leaves out a release that has binary files: executables, native modules,
# archives, symlinks. Images and WOFF or WOFF2 web fonts are fine; TTF and OTF fonts are not
# (https://orca.dev/plugins/add). v0.2.0 carried remora's builds and was left out, so this fails,
# naming them, when the commit has any other file Git sees as binary, or a symlink or submodule.
set -euo pipefail
bad=$(
  git ls-files --eol | grep '^i/-text' | cut -f2- | grep -v -i -E '\.(png|jpe?g|gif|webp|avif|woff2?)$' || true
  git ls-files --stage | awk '$1 == "120000" || $1 == "160000"' | cut -f2- || true
)
if [ -n "$bad" ]; then
  echo "::error::Orca's catalog would leave this release out because of these files:"
  echo "$bad"
  exit 1
fi
echo "No binary files Orca's catalog refuses, among $(git ls-files | wc -l) files."
