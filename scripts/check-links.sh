#!/usr/bin/env bash
# Refuse a program that would not load on every computer the package is installed on.
#
#   scripts/check-links.sh <glibc> <program>...
#
# The package is built once, against the newest libraries, and installed on
# computers whose libraries are older. A library whose name differs between
# the two (OpenSSL 3 and 4), or a glibc newer than the older computer has,
# loads where it was built and nowhere else, and nothing in the build says so.
#
# So a program may link only the libraries named below, each a decision that
# its name is the same everywhere (the loader, ld-linux-*, always is), and may
# need no glibc symbol newer than <glibc>. A program linked with
# -z pack-relative-relocs needs glibc 2.36 for that alone, which counts.
# Adding a library, or raising <glibc> where this is called, is a decision to
# check against Omarchy's stable ring; a library goes in both recipes'
# depends too.
#
# Called by package() in both recipes on what the package installs, and by
# bin/check on the debug builds; tested by scripts/tests/check-links.py.
set -euo pipefail
# Force English readelf output so non-English locales cannot bypass glibc checks.
export LC_ALL=C
unset LANGUAGE

# Every program: glibc, the compiler's runtime, and libcurl (libcurl.so.4 keeps
# a stable SONAME across OpenSSL 3->4 upgrades; never link libssl/libcrypto directly).
everywhere='libc.so.6 libm.so.6 libgcc_s.so.1 libcurl.so.4'
# The window alone (a file named omacloud-app): GTK and what it is made of.
window='libgtk-4.so.1 libglib-2.0.so.0 libgobject-2.0.so.0 libgio-2.0.so.0
libpango-1.0.so.0 libpangocairo-1.0.so.0 libcairo.so.2 libcairo-gobject.so.2
libgdk_pixbuf-2.0.so.0 libgraphene-1.0.so.0'

(($# >= 2)) || { echo 'usage: scripts/check-links.sh <glibc> <program>...' >&2; exit 2; }
ceiling=$1
shift

failed=0
for program in "$@"; do
  allowed=" $everywhere "
  [[ ${program##*/} != omacloud-app ]] || allowed+="$window "
  allowed=${allowed//$'\n'/ }
  # readelf's exit status says whether it could read the file.
  dynamic=$(readelf -dW -- "$program" 2>/dev/null) && versions=$(readelf -VW -- "$program" 2>/dev/null) \
    || { echo "$program is not a program readelf can read, so what it links is not known" >&2; failed=1; continue; }
  while IFS= read -r library; do
    [[ $library != ld-linux-* && $allowed != *" $library "* ]] || continue
    echo "$program links $library, which scripts/check-links.sh does not allow" >&2
    failed=1
  done < <(sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p' <<< "$dynamic")
  needs=$({
    grep -oE 'Name: GLIBC_[0-9][0-9.]*' <<< "$versions" | sed 's/.*_//'
    ! grep -q 'Name: GLIBC_ABI_DT_RELR' <<< "$versions" || echo 2.36
  } | sort -Vu | tail -n 1)
  if [[ -n $needs && $(printf '%s\n' "$needs" "$ceiling" | sort -V | tail -n 1) != "$ceiling" ]]; then
    echo "$program needs glibc $needs, above the $ceiling the package allows" >&2
    failed=1
  fi
done
exit "$failed"
