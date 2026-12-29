# Changelog

What changed in each release of RustInker-X3, newest first. Versions cover the firmware and
the companion together.

## v0.2.0 (2026-12-30)

The tokens release: whole decks, counts at the table, and a full audit of the code.

### New

- **Decks.** Paste a Moxfield or Archidekt link on the companion's Tokens tab, untick the
  tokens you do not need, and the X3 fetches the rest at the next Receive. Up to 10 decks of
  40 tokens. **Update** reads a deck again; **Remove** takes it off the X3.
- **Tokens screen** on the X3, with a row of decks above a row of their tokens, and a Tokens
  card on Home. Tokens you send one by one are under **Single tokens**.
- **Counts under the card.** A token sits at the top of the screen. The strip below it shows
  how many are in play and how many +1/+1 counters they carry. The side keys change the
  number. Counts survive sleep and a restart, and each deck keeps its own.
- **Tokens and pictures are separate**, on the X3 and on the companion's page.
- **An open picture stays on the screen through sleep**, and so does one a Receive just showed.
- **Lists roll over** at both ends.

### Changed

- The firmware image is 16 % smaller than v0.1.1, with decks and counts added.
- Previews on the companion's page show the exact screen of the X3: article pages in the
  device's font, and a token with its strip.
- On a phone, the companion's page scrolls to search results and to the token you choose.
  Form fields have a clearer edge.
- Dependencies updated for six security advisories in host code. CI now checks for new
  advisories every Monday, and checks the firmware's stack use.

### Fixed

- X3: holding Confirm could answer the question it had just opened.
- X3: Wi-Fi setup could report success through another saved network.
- Companion: when Scryfall was down, a search said that there were no tokens.
- Companion: an item that could not be read stayed on "Preparing".
- Companion: an interrupted daily backup stopped the rest of that day's backups.
- Companion: an article whose download broke off was not tried again.
- Page: the inbox stopped refreshing after one failed request, and a refresh cancelled
  "Tap again to cancel". An expired login now says so.

### Removed

- Serial commands from the first tests of the hardware: `read`, `partial`, `imu`,
  `panel sleep` and `sd probe high|low|float`.

### Update

- **Companion:** back up first. The database moves to version 6 at the first start, and an
  older image cannot open it. See
  [Backups and updates](docs/COMPANION_SETUP.md#backups-and-updates).
- **X3:** write the new image to `app1`. The card stays as it is. See
  [Update](docs/INSTALL.md#update-rustinker-x3).
- The order does not matter. Decks need both.

### Known limits

- Tested on one X3 (ESP32-C3 revision 4, 16 MB flash, UC8253 panel). UC8279 panels are not
  supported.
- Not tested: decks over the internet route, and on the device a power cut while a deck is
  copied (the host tests cut it at many points).
- Battery life over a week has not been measured.
- Moxfield and Archidekt are independent sites with their own terms of use. They can change or
  block access at any time.

## v0.1.1 (2026-11-02)

- **Switch firmware** in the Device menu starts the firmware in the other slot, whatever it is.
  It was "Back to CrossPoint".
- **Screen capture:** `capture on` on the serial console, with `tools/capture.py`, saves every
  frame the X3 draws as a PNG.
- The documentation is rewritten for readers.

## v0.1.0 (2026-11-02)

First public release: an offline article reader and a Magic: The Gathering token display, fed
by a companion server at home.
