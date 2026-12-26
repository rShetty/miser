#!/bin/sh
set -eu
[ "$#" -eq 1 ] || { echo "Usage: $0 TESSDATA_DIR" >&2; exit 2; }
dest=$1
revision=65727574dfcd264acbb0c3e07860e4e9e9b22185
mkdir -p -- "$dest"
staging=$(mktemp -d "$dest/.tessdata.XXXXXX")
trap 'rm -f -- "$staging/eng.traineddata" "$staging/osd.traineddata"; rmdir -- "$staging"' EXIT
for lang in eng osd; do
    curl --proto '=https' --tlsv1.2 -fsSL --retry 2 --max-time 30 \
        "https://raw.githubusercontent.com/tesseract-ocr/tessdata_fast/$revision/$lang.traineddata" \
        -o "$staging/$lang.traineddata"
done
(
    cd "$staging"
    if command -v sha256sum >/dev/null 2>&1; then
        set -- sha256sum
    else
        set -- shasum -a 256
    fi
    "$@" -c - <<'SUMS'
7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2  eng.traineddata
9cf5d576fcc47564f11265841e5ca839001e7e6f38ff7f7aacf46d15a96b00ff  osd.traineddata
SUMS
)
chmod 0644 "$staging/eng.traineddata" "$staging/osd.traineddata"
mv -f -- "$staging/eng.traineddata" "$staging/osd.traineddata" "$dest/"
