#!/usr/bin/env bash
# Makes every icon the bundler reads from `icon.png`. README.md says what each
# system asks for. Needs ImageMagick 7 and the packages of `../ui`.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The tile alone, without the empty surround and the traces of alpha in it.
magick icon.png -crop 770x770+127+127 +repage \
    -channel A -level 5%,100% +channel -crop 768x768+1+1 +repage "$work/tile.png"

# icon <canvas> <margin> <file>: the tile on a canvas, its edges on whole pixels.
icon() {
    local side=$(($1 - 2 * $2))
    magick "$work/tile.png" -filter Box -resize "${side}x$side" \
        -background none -gravity center -extent "$1x$1" -strip "PNG32:$3"
}

# Linux: the margins of Papirus, and those of its largest size beyond it.
for each in 16:0 22:1 24:2 32:2 48:4 64:4 128:8 256:16; do
    size=${each%:*}
    icon "$size" "${each#*:}" "${size}x$size.png"
done

# Windows: nearly the whole canvas. Tauri shows the first size in a window.
windows=()
for size in 32 16 20 24 30 36 40 48 60 64 72 80 96 256; do
    icon "$size" $((size / 24)) "$work/$size.png"
    windows+=("$work/$size.png")
done
magick "${windows[@]}" icon.ico

# macOS: a tile of 824 in 1024 with corners of 185. The corners, the light along
# the top and the shade along the bottom are drawn again to that shape.
shape='roundrectangle 0,0 823,823 185,185'
magick -size 824x824 xc:black -fill white -draw "$shape" "PNG24:$work/mask.png"
magick "$work/mask.png" -fill black \
    -draw 'roundrectangle 0,14 823,837 185,185' "PNG24:$work/light.png"
magick "$work/mask.png" -fill black \
    -draw 'roundrectangle 0,-13 823,810 185,185' "PNG24:$work/shade.png"
magick "$work/tile.png" -resize 824x824 -alpha off \
    -fill '#206c75' -draw 'rectangle 0,0 823,15 rectangle 0,0 80,95 rectangle 743,0 823,95' \
    -fill '#e5e5e5' -draw 'rectangle 0,806 823,823 rectangle 0,735 80,823 rectangle 760,735 823,823' \
    \( "$work/light.png" -evaluate multiply 0.23 \) -compose Screen -composite \
    \( "$work/shade.png" -evaluate multiply 0.16 -negate \) -compose Multiply -composite \
    "$work/mask.png" -alpha off -compose CopyOpacity -composite \
    -background none -gravity center -compose Over -extent 1024x1024 "PNG32:$work/macos.png"
../ui/node_modules/.bin/tauri icon "$work/macos.png" --output "$work/macos" > /dev/null 2>&1
cp "$work/macos/icon.icns" icon.icns
