# oriel on the Steam Frame

On Valve's Steam Frame, oriel shows a computer's displays as screens around
you, over the headset's view of the room. A Bluetooth keyboard and mouse are
all you need; controllers work too. It runs on the headset itself: the
computer needs only oriel, not Steam.

It shows up to four screens from one computer. Each is one of the computer's
displays or an extra one made for the headset.

This is new. It has been tested with a simulated headset, not yet with a
Frame.

## Install

On the computer, share it with oriel (see [usage.md](usage.md)). For more than
one screen it has to run this version or later.

On the headset:

1. Pair the keyboard and mouse in the headset's Bluetooth settings.
2. Get `oriel-steam-frame-*.tar.gz` from the
   [latest prerelease](https://github.com/FruitieX/oriel/releases), or build it
   with `nix develop .#frame --command scripts/build-frame.sh` (it ends up in
   `dist/`).
3. Unpack and install it, in desktop mode's terminal (Konsole) or over SSH:

   ```sh
   tar xf oriel-*.tar.gz
   ./oriel/install.sh
   ```

   This installs to `~/.local/share/oriel-vr` and adds an entry to Steam. If
   Steam does not take it, right-click oriel in desktop mode's application menu
   and choose Add to Steam.
4. Start oriel from the Steam library (Non-Steam). Choose Add a computer, and
   enter the computer's address and the PIN it shows.

The next time it connects to that computer by itself, with the screens where
they were.

To update, run the new version's `install.sh`. `install.sh --uninstall` removes
it.

## Keys

Hold Ctrl+Alt+Shift (Control+Option+Shift on a Mac keyboard) and:

| | |
| --- | --- |
| drag | move the screen under the pointer |
| right drag | make it larger or smaller |
| wheel | bring it closer or push it away |
| C | centre the screens on where you look |
| L | line the screens up in a row |
| N | add a screen |
| W | remove the screen under the pointer |
| P | show or hide the room |
| M | the menu: screens, settings, other computers |
| Q | disconnect |

The mouse goes from one screen to the next as they hang in the room, however
the computer has its displays arranged. While SteamVR's own menu is open,
keyboard and mouse are SteamVR's.

With a controller, the trigger clicks where it points, the grip carries a
screen (the stick then changes its distance), and the stick scrolls. Menu or
View opens the menu. A controller does nothing until its trigger or grip is
used, so it can lie on the table.

## Sharp text

The headset has far fewer pixels per degree than a monitor on a desk, so:

- Bring screens closer or make them larger, until text is easy to read.
- 1920×1080 or 2560×1440 screens are read more easily than 3840×2160 ones. On
  a Mac, extra screens of 2880×1620 pixels and more are Retina ones.
- Try without Smooth small text in the menu: sharper, but small text may
  shimmer when the head moves.

## If something is wrong

- The log is `~/.local/state/oriel/vr.log` (and `vr.log.old`, from the time
  before).
- "oriel may not read the keyboard and mouse" in the menu: the user has to be
  in the `input` group (it is by default). Mice and keyboards have to be real
  ones: Steam's virtual ones are left alone, and touchpads are not supported.
- No picture but a connection: the log says which decoder is used. It should
  say V4L2 for HEVC and H.264. Decoding on the CPU is slow; `decoding =
  "software"` in `~/.config/oriel/client.toml` forces it, to compare.
- Bitrate, codec and sound come from the same settings as the desktop app's.
  `~/.local/bin/oriel` opens it in desktop mode.

## Other headsets

`oriel vr` works on Linux with any OpenXR runtime that takes Vulkan (SteamVR,
Monado, WiVRn). Whether the room can be shown is up to the headset.
