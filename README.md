# The Old Bill

A Linux GTK4 application for exploring street-level crime from the
[UK Police API](https://data.police.uk/). Search by latitude, longitude and
optionally a month (`YYYY-MM`); leave the month blank for the latest available
data. The default coordinates are in Leicester. The API searches within one
mile of the point, and the reported locations are approximate, not exact crime
locations. Data availability and geographic coverage depend on the API.

## Run as a Flatpak

Install Flatpak and flatpak-builder, and enable the
[Flathub remote](https://flatpak.org/setup/). From this directory run:

```sh
flatpak install flathub org.gnome.Platform//49 org.gnome.Sdk//49 org.freedesktop.Sdk.Extension.rust-stable//25.08
flatpak-builder --user --install --force-clean build-dir io.github.mikaeldui.TheOldBill.json
flatpak run io.github.mikaeldui.TheOldBill
```

The app needs network access to retrieve police data. Flatpak downloads the
locked Cargo dependencies before building; the build itself runs offline.
After changing dependencies, regenerate `cargo-sources.json` from `Cargo.lock`
with [flatpak-cargo-generator](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo).

## Development

Install Rust and the GTK4 development libraries, then run `cargo run` or
`cargo test`. Internet access is required for searches.
