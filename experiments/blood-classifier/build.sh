#!/bin/sh
# Build the Blood classifier cdylib for the current host.
set -eu
cd "$(dirname "$0")"
export PATH="$HOME/.blood/bin:$PATH"

case "$(uname -s)" in
    Darwin) name="libmiser_blood_classifier.dylib" ;;
    *)      name="libmiser_blood_classifier.so" ;;
esac

blood build --release --emit cdylib -o "$name"
echo "built $PWD/$name"
