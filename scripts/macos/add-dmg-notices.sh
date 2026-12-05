#!/usr/bin/env bash
# Put the licence and notices next to the app in each disk image Tauri built.
# Cisco's OpenH264 binary licence (condition 4) wants its full text wherever
# licensing information is presented to the user; Tauri's DMG bundler has no
# option for extra files, so the image is opened, extended and compressed
# again. The updater artifact (.app.tar.gz) is not touched.
#
# Usage: add-dmg-notices.sh <notices.rtf> <image.dmg>...
set -euo pipefail

notices=$1
shift
[ -f "$notices" ] || { echo "no notices file: $notices" >&2; exit 1; }
[ "$#" -gt 0 ] || { echo "no disk image given" >&2; exit 1; }

for dmg in "$@"; do
  work=$(mktemp -d)
  hdiutil convert "$dmg" -format UDRW -o "$work/rw.dmg" -quiet
  # Room for the file: 4 MiB beyond the current size, in 512-byte sectors.
  read -r _ current _ < <(hdiutil resize -limits "$work/rw.dmg")
  hdiutil resize -sectors $((current + 8192)) "$work/rw.dmg"
  mkdir "$work/mnt"
  hdiutil attach "$work/rw.dmg" -nobrowse -noautoopen -mountpoint "$work/mnt" -quiet
  cp "$notices" "$work/mnt/License and Notices.rtf"
  hdiutil detach "$work/mnt" -quiet
  hdiutil convert "$work/rw.dmg" -format UDZO -imagekey zlib-level=9 -o "$work/out.dmg" -quiet
  mv -f "$work/out.dmg" "$dmg"
  rm -rf "$work"
  # Fail the build if the file did not make it in.
  check=$(mktemp -d)
  hdiutil attach "$dmg" -nobrowse -noautoopen -readonly -mountpoint "$check" -quiet
  present=0
  [ -f "$check/License and Notices.rtf" ] && present=1
  hdiutil detach "$check" -quiet
  rmdir "$check"
  [ "$present" = 1 ] || { echo "notices missing from $dmg" >&2; exit 1; }
  echo "added License and Notices.rtf to $dmg"
done
