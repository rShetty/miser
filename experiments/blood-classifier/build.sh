#!/bin/sh
# Build the Blood classifier cdylib for the current host.
set -eu
cd "$(dirname "$0")"
if ! command -v blood >/dev/null 2>&1; then
    export PATH="$HOME/.blood/bin:$PATH"
fi

case "$(uname -s)" in
    Darwin) name="libmiser_blood_classifier.dylib" ;;
    MINGW*|MSYS*|CYGWIN*) name="miser_blood_classifier.dll" ;;
    *) name="libmiser_blood_classifier.so" ;;
esac

blood build --release --emit cdylib -o "$name"
echo "built $PWD/$name"
