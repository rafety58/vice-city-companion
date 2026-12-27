# Vice City Companion

A persistent canine companion mod for GTA VI, built for PengVIn.

## Features

- Spawn and manage up to 10 canine companions.
- Choose from 18 breeds and 46 model variants.
- Persist the selected dog model between sessions.
- Command the pack to follow, stay, sit, rest, sniff, and dig.
- Issue commands to one companion through its individual interaction prompt.
- Manage the roster and dismiss individual companions.
- Use a radial menu for companion and pack management.

## Controls

| Input | Action |
|---|---|
| Ctrl + Shift + F7 | Open companion scanner |
| F6 | Toggle radial menu |
| LB + Left Stick Click | Toggle radial menu with a controller |
| Mouse / Right Stick | Navigate radial menu |
| A | Confirm selection |
| B / Escape | Go back |
| F8 | Call companion |
| F9 | Follow |
| F10 | Stay |

The radial menu is a toggle: activate it once to open, then activate it again to close.

## Individual companion commands

When the `COMMAND COMPANION` prompt appears for a nearby dog, activate it to open the individual command list. Follow, Stay, Sit, Lie Down, Sniff, and Dig are sent to the companion captured when that list opens. Its target remains fixed while the list is open, even if proximity focus moves to another nearby dog.

The F9/F10 shortcuts and radial command wheel remain pack-wide controls.

## Building

This project uses the PengVIn SDK from the surrounding source tree.

From the mod directory, run:

- `cargo fmt --check`
- `cargo test`
- `cargo build --release`

The compiled library is `target/release/libvice_city_companion.so`.

## Installation

Copy the compiled library into `~/.local/share/PengVIn/mods/vice-city-companion/` and keep `mod.toml` alongside it.

## Compatibility

Developed against GTA VI build 1.0.2.1 (timestamp `1794606036`) using PengVIn.

## License

MIT. See [LICENSE](LICENSE).
