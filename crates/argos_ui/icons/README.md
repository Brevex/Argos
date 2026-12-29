# Icons

`icon.png` is the drawing: a tile of 768×768 in the middle of 1024×1024, on
transparency. `build.sh` makes everything beside it, and the bundler reads that
through the `bundle.icon` list in `tauri.conf.json`. To change the icon, replace
`icon.png` with a tile of the same place and size, and run the script. It needs
ImageMagick 7 and `npm ci` in `../ui`. The colours along the edges of the macOS
tile are those of this drawing, and stand in the script.

| System | Sizes | Tile |
| --- | --- | --- |
| Linux | 16, 22, 24, 32, 48, 64, 128, 256 | 16, 20, 20, 28, 40, 56, 112, 224 |
| Windows | 16, 20, 24, 30, 32, 36, 40, 48, 60, 64, 72, 80, 96, 256 | all but 1/24 on each side |
| macOS | 16 to 1024 | 824 in 1024, corners of 185 |

Linux has the sizes and margins of the Papirus icon theme up to 64, and the
margin of its 64 beyond that. Papirus has no larger ones, but desktops ask for
them. The sizes of Windows are the ones that Microsoft lists for its display
scales. macOS puts no shape around the icon of an app like this one, so the
corners, the light along the top and the shade along the bottom are drawn again
to the shape that its icons have.

The first PNG of the list, and the first size in `icon.ico`, is the icon of the
window while it is open.
