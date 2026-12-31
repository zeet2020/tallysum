#!/usr/bin/env bash
# Prints the license of every library TallySum is built from. Identical texts are printed once.
set -euo pipefail
cd "$(dirname "$0")"

cat <<'TEXT'
TallySum is under the MIT license. It contains the libraries and fonts listed here.

Libraries marked MPL-2.0 are used unmodified. Their source is at the link next to the name,
the license text at https://www.mozilla.org/MPL/2.0/.

The AppImage also carries unmodified system libraries of the Ubuntu release it was built on,
among them WebKitGTK and GTK (LGPL). Their copyright files are inside it under usr/share/doc
and their source code is available from https://packages.ubuntu.com.

TEXT
for font in ui/fonts/*-LICENSE.txt; do printf '\n===== %s\n\n' "$font"; cat "$font"; done

declare -A printed
while IFS=$'\t' read -r name version license url manifest; do
  printf '\n===== %s %s | %s | %s\n' "$name" "$version" "$license" "$url"
  for file in "$(dirname "$manifest")"/{LICENSE,LICENCE,COPYING,COPYRIGHT,NOTICE}*; do
    [ -f "$file" ] || continue
    hash=$(sha256sum < "$file")
    if [ -n "${printed[$hash]:-}" ]; then
      echo "(same text as $(basename "$file") of ${printed[$hash]})"
    else
      printed[$hash]="$name $version"
      printf '\n'; cat "$file"
    fi
  done
done < <(cargo metadata --manifest-path src-tauri/Cargo.toml --locked --format-version 1 |
  jq -r '.packages[] | select(.source) | [.name, .version, .license // "see link", .repository // "-", .manifest_path] | @tsv')
