# The Old Bill

A Linux GTK4 application for exploring street-level crime from the
[UK Police API](https://data.police.uk/). Search for a police force or
neighbourhood by name. Results appear as the app loads the neighbourhood list
for each force; at most 200 matching results are shown. Select a force to see
its details and senior officers, or a neighbourhood to see its team, events,
priorities and other available information. Selecting a neighbourhood also
centres the map on it.

On startup the app searches the default coordinates in Leicester and
requests the device location through the desktop location portal. If permission
is granted and the reported position is within the UK, it searches that
location instead; otherwise it keeps the default. Editing the search or
selecting a result prevents a late location response from replacing it.
The map uses the latest available API data within one mile of the selected
point; moving the map does not change the search point. Reported locations are
approximate, not exact incident locations. Coverage depends on the API.

The interactive map uses OpenStreetMap data provided by
[OpenFreeMap](https://openfreemap.org/) and includes 3D buildings where data is
available. Use **Layers** beside **Hide search** to independently show crimes,
outcomes, neighbourhoods and stop and search. Crimes appear as markers or numbered
clusters; click a cluster to zoom in and a marker for details. **View crime
results** includes crimes without mappable coordinates. The map fills the
window; use **Hide search** to collapse the panel. The app and map follow the
system light or dark preference. Use the map buttons to zoom or reset north and
tilt. Hold and drag the right mouse button (or Ctrl and the left mouse button)
to rotate and tilt the map; the wheel continues to zoom.

Enable the neighbourhood layer to load and outline the neighbourhoods of the
police force covering the selected point. Click a neighbourhood for its name.
Boundaries appear progressively and may take time to load; the panel reports
progress, rate-limit retries and unavailable boundaries. Coverage depends on
the UK Police API, and changing locations or switching the layer off cancels
the previous boundary load.

Successful police API responses are cached locally. When a request fails, a
matching cached response is used if available and identified as cached; it may
be outdated. Only previously loaded data is available offline, and location
results are cached for the exact coordinates requested. The search index may
be incomplete offline. Map styles and tiles are not cached for offline use.
The cache includes search locations and police data and is retained until
removed from `$XDG_CACHE_HOME/the-old-bill` (normally `~/.cache/the-old-bill`;
for Flatpak, `~/.var/app/io.github.mikaeldui.TheOldBill/cache/the-old-bill`).

The map sends the viewed area to OpenFreeMap when loading map tiles.
Selected coordinates are sent to the UK Police API. Device location is checked
locally against the approximate, public-domain
[Natural Earth 1:10m country boundaries](https://www.naturalearthdata.com/).
MapLibre GL JS is bundled under its [license](src/vendor/maplibre/LICENSE.txt).

## Run as a Flatpak

Install Flatpak and flatpak-builder, and enable the
[Flathub remote](https://flatpak.org/setup/). From this directory run:

```sh
flatpak install flathub org.gnome.Platform//49 org.gnome.Sdk//49 org.freedesktop.Sdk.Extension.rust-stable//25.08
flatpak-builder --user --install --force-clean build-dir io.github.mikaeldui.TheOldBill.yaml
flatpak run io.github.mikaeldui.TheOldBill
```

The app needs network access to retrieve police and map data. Flatpak downloads the
locked Cargo dependencies before building; the build itself runs offline.
After changing dependencies, regenerate `cargo-sources.json` from `Cargo.lock`
with [flatpak-cargo-generator](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo).

## Development

Install Rust, GTK4, libadwaita and WebKitGTK 6.0 development libraries, then
run `cargo run` or `cargo test`. Internet access is required for searches and
map tiles.

Alternatively, on Linux, open the repository in VS Code and select **Dev
Containers: Reopen in Container**. The container includes Rust and the GTK4,
libadwaita and WebKitGTK development libraries. Run `cargo test`, `cargo build`
or `cargo run` in its terminal. Running the GUI also requires a display server
connection; configuring display forwarding depends on your host and container
setup.

The dev container passes the host's `/dev/dri` devices through and grants the
`vscode` user the render-device groups for hardware-accelerated graphics.
This gives container processes access to the host GPU devices. It requires a
Linux host with a DRM render device and compatible Mesa drivers; container
startup fails if `/dev/dri` or a render device is unavailable. Rebuild the
container after changing its configuration. GPU passthrough does not by itself
guarantee that WebKit uses hardware acceleration.

The dev container shares the host desktop session bus so the app can follow
appearance changes. This requires `XDG_RUNTIME_DIR` to point to the host's
graphical session and gives container processes access to host session-bus
services.

Some containers prevent WebKit's nested sandbox from mounting `/proc`. To avoid
the resulting crash, the dev container configures Cargo to disable WebKit's
web-content sandbox when running programs or tests on
x86-64 or ARM64 Linux. **Untrusted web content has less protection.** Reopen the
container to apply this configuration. It does not affect normal runs outside
the dev container or the Flatpak. An accessibility-bus warning may still appear
if the container has no accessibility service.

For other containers with the same restriction, prefer running outside the
container or using the Flatpak. If you accept the security risk for local
development, use
`dbus-run-session -- env WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1 cargo run`.
