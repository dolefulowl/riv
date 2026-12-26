# riv (Rust Image Viewer)

A fast viewer for folders of photos on Linux, written in Rust. It shows a whole folder as one grid that you can zoom and pan freely.

![riv opens a folder from the terminal, zooms into photos and goes fullscreen](assets/demo.webp)

The idea is to spend quality only where you look: a photo is loaded at full resolution when it fills the screen, while the rest stay as light copies. This way even a folder of large photos moves smoothly.

## Features

- Zoom from the whole folder down to single pixels, with smooth animation
- The needed quality is loaded in the background, neighboring photos are prepared ahead
- Arrow keys go through the photos as if they were one endless row
- Thumbnails are cached, so a folder opens faster the second time
- JPEG, PNG and WebP, including EXIF rotation and transparency

## Build

You need a recent Rust and a Vulkan driver for your GPU. On Arch Linux:

```sh
sudo pacman -S --needed base-devel rust vulkan-icd-loader wayland libxkbcommon
cargo build --release
```

The program is `target/release/riv`. To run it as `riv` from anywhere:

```sh
sudo install -Dm755 target/release/riv /usr/local/bin/riv
```

## Usage

```sh
riv ~/Pictures                 # one folder
riv ~/Pictures/a ~/Pictures/b  # several folders in one grid
riv one.jpg two.png            # only these photos
riv --open photo.jpg           # open a photo and browse its folder
riv --browse ~/Pictures        # choose a folder first
```

| Input | Action |
|---|---|
| Wheel | zoom to the cursor |
| Left button | move |
| Double click | fit a photo to the screen, again to go back |
| Right `Shift` | one step back: close view, whole photo, grid |
| `Backspace` or `:` | browse folders, one level up |
| `Q` / `Esc` | quit |

The other keys depend on what is on the screen:

| Input | Grid | Whole photo | Zoomed in |
|---|---|---|---|
| Arrows | choose a photo | neighboring photo | move over the photo |
| `Enter` | open the chosen photo | | |
| `Del` / `End` | | zoom in | zoom in / out |
| `+` / `-` | number of columns | zoom in | zoom in / out |

`Backspace` or `:` shows the neighboring folders as tiles with covers. The number is how many photos a folder has. If there are none, the cover comes from its subfolders.

| Input in the folders | Action |
|---|---|
| Arrows, wheel, click | choose a folder |
| `Enter`, double click | open its photos, or look inside if it has none |
| `Tab` | look inside |
| Right `Shift`, `Backspace`, mouse back button | one level up |
| Click on the path | go to that level |
| Letters | show only the folders with them in the name |
| `Ctrl+A` | select the path: copy it with `Ctrl+C`, erase it, or type another one and press `Enter` |
| `Ctrl+V` | go to a copied path |
| `Esc` | back to the photos |

Copying and pasting need `wl-clipboard`, or `xclip` on X11.

Subfolders and hidden files are skipped. Run `riv --help` for all options.

## Opening photos from a file manager

Create `~/.local/share/applications/riv.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=riv
Exec=/usr/local/bin/riv --open %F
Icon=view-grid
Terminal=false
Categories=Graphics;Viewer;
MimeType=image/jpeg;image/png;image/webp;
```

Then make it the default:

```sh
xdg-mime default riv.desktop image/jpeg image/png image/webp
```

All photos opened with `--open` share one window.

## Good to know

- Tested on one machine so far: Arch Linux, Hyprland (Wayland), NVIDIA. Other setups should work, but nobody has tried them yet.
- It can use about 1.6 GB of video memory when you look at large photos up close.
- Color profiles are ignored, so wide-gamut photos may look slightly different.
- Photos larger than 16384 pixels on a side are scaled down to that size.
- New files in a folder appear after a restart.
- The thumbnail cache in `~/.cache/riv` is never cleaned. It is safe to delete.

## Development

```sh
cargo test --release
cargo run --release --example gen -- testdata/photos 60    # make test photos
target/release/riv testdata/photos --cache testdata/cache --bench testdata/out    # measure without a window
```
