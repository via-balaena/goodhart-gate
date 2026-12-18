#!/bin/sh
# Lists what `cargo publish` would upload and stops with status 1 if a path is outside the
# names below, or if a listed file holds the path of someone's home directory. It uploads
# nothing and needs no network.
set -eu
cd "$(dirname "$0")/.."

allowed=".cargo_vcs_info.json .github .gitignore Cargo.lock Cargo.toml Cargo.toml.orig
LICENSE-APACHE LICENSE-MIT README.md SPEC.md docs examples rust-toolchain.toml scripts src
tests vectors"

files=$(cargo package --list --locked --offline --allow-dirty)
count=$(printf '%s\n' "$files" | wc -l | tr -d ' ')
bad=0
for f in $files; do
    top=${f%%/*}
    case " $(echo $allowed) " in
        *" $top "*) ;;
        *) echo "not a file for the package: $f"; bad=1 ;;
    esac
    # Written in two parts so that this script doesn't find itself.
    if [ -f "$f" ] && grep -q -e '/Us''ers/[A-Za-z]' -e '/ho''me/[a-z]' "$f"; then
        echo "a home directory's path in: $f"
        bad=1
    fi
done
[ "$bad" -eq 0 ] || exit 1
echo "$count files, each under an allowed name, none with a home directory's path"
