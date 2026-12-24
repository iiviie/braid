# braid

Download one large file over several internet connections at once, even when
they belong to different computers on different networks.

Your PC downloads from the start of the file over Wi-Fi. A laptop on mobile data
downloads from the end. When both are back on the same network, braid copies the
missing parts across and checks every piece.

    main PC   (home Wi-Fi)       ─────────────►
                                               meet in the middle
    laptop    (mobile hotspot)                 ◄─────────────

## Install

Download the program for your system from
[Releases](https://github.com/iiviie/braid/releases) and run it. It is a single
file, and it opens its interface in your browser.

- **Windows:** SmartScreen may warn that the program is unrecognised, because it
  is not signed. Choose *More info*, then *Run anyway*. When the firewall asks,
  allow *private networks* so that your other computers can connect.
- **macOS and Linux:** run `chmod +x` on the file first. On macOS, also run
  `xattr -d com.apple.quarantine` on it.

To build it yourself, install [Rust](https://rustup.rs) and run
`cargo build --release`.

## Use two computers

1. On the main PC, choose **Add links** and paste a direct link to the file.
2. Choose **Add helper** and copy the ticket. Send it to the other computer in
   any way you like. Treat it like a password, because it contains the link.
3. On the other computer, choose **Add links** and paste the ticket.
4. Connect both to the same network when you are ready, and leave braid open.
   They find each other and finish the file.

You can move the helper to your network at any time, before or after the parts
meet. For the fastest copying, connect the computers by cable.

If the site gives every visitor a different link, get a second link on the helper
and paste it below the ticket. braid checks that it leads to the same file.

## Use one computer with two connections

If you can connect your phone by USB and turn on USB tethering, you do not need
a second computer. Open **Settings**, tick both connections under *Download
through*, and braid uses them together. There is nothing to merge afterwards.

This also works on a helper, and a computer that is on your Wi-Fi and a phone's
connection at the same time can send its parts while it downloads.

## How fast is it?

RESULTS

## Good to know

- **It needs direct links to files.** It does not extract links from web pages,
  and the server must support partial downloads, as most do.
- **Downloads resume** after a restart, a crash or a lost connection. If a link
  expires, add a fresh link to the same file and it carries on.
- **Nothing is sent to anyone else.** There is no account and no server in
  between. Machines that are apart do not talk at all, which is why they work from
  opposite ends.
- **Copying between machines** is authenticated with the ticket's secret, and
  every piece is checked. Control messages are encrypted. The file contents are
  not, so other people on the same network could see them.
- **The interface has no password** and only accepts connections from the same
  computer.

[docs/design.md](docs/design.md) explains how it works.

## Tests

    cargo test                                        # everything on one machine
    cargo test --release -- --ignored --nocapture     # top speeds
    python3 test/lab.py                               # simulated networks, needs Docker

## License

MIT
