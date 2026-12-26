# riv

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
```

| Input | Action |
|---|---|
| Wheel | zoom to the cursor |
| Left button | move |
| Double click | fit a photo to the screen, again to go back |
| `Enter` | show a photo at 1:1: the open one, or the one in the center of the screen |
| Right `Shift` | back: from 1:1 to the whole photo, then to the grid |
| Arrows | neighboring photo, when one is open |
| Arrows in the grid | move by a row or a column, if there is more beyond the screen |
| `+` / `-` | number of columns |
| `:` | open another folder |
| `Q` / `Esc` | quit |

After `:` type a path or walk through the folders. The number on the right is how many photos a folder has.

| Input after `:` | Action |
|---|---|
| Text | filter the folders |
| Up / Down | choose a folder |
| `Tab` / Right | look inside it |
| Left | one level up |
| `Enter` | open it as a grid |
| `Ctrl+W` / `Ctrl+U` | erase the last part / everything |
| `Esc` | close the prompt |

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
