# How braid works

braid downloads one file over several internet connections that belong to
different machines, then merges the parts over the local network.

    lead    (home Wi-Fi)   ----> pieces from the front --->
                                                            meet in the middle
    helper  (hotspot)      <---- pieces from the back  <---

    later, on the same network:  helper ==== missing pieces ====> lead

## The constraint that shapes everything

While downloading, the machines may be on different networks and unable to
talk to each other. Splitting the file in advance does not work well, because
mobile data speeds swing a lot and one side would finish early and sit idle.

So there is no fixed split. The lead works from the front, the helper works
from the back, and wherever they meet is the right split for the speeds they
really had. With more helpers, the file is divided into regions and each region
is worked from both ends.

## Pieces

The file is cut into fixed-size pieces (1 to 16 MiB, depending on file size).
A piece is the unit of verification, resume and transfer. Each one is hashed
with BLAKE3 while it streams in from the internet.

## Spans

A request per piece would waste a round trip each time. Workers instead take a
span, a run of neighbouring pieces, and stream it in one HTTP range request.
When a worker runs out of free pieces it takes the back half of the largest
active span, and the previous owner stops early. That keeps every connection
busy until the end.

A span is sized to take a connection about 8 seconds. Machines that are apart
overlap if either leaves gaps, so unfinished spans must stay close together. For
the same reason, a connection that falls far behind the others has its span taken
over, as does one that has been silent for 2 seconds.

## File identity

Two machines can hold different URLs for the same file, because many hosts issue
links per visitor. braid identifies a file by its size plus a hash of its first
and last 64 KiB, not by its URL.

## Tickets

The lead produces a ticket: a line of text holding the URL, the file identity,
the piece size, the helper's position and a random crew secret. Pasting it on
the helper is the only setup step. Treat it like a password.

## Joining up

Machines in a crew announce themselves by UDP on the local network. On contact:

1. Both prove they know the crew secret by challenge and response.
2. They exchange which pieces they have, and keep exchanging changes.
3. The side that wants the whole file pulls missing pieces over several TCP
   connections, with requests queued ahead so the link never idles.
4. Every received piece is checked against its hash before it counts.

A machine drops a piece it is still downloading if the other side already has it,
because copying is faster.

If they meet before the download is finished, both keep downloading and announce
the spans they are working on, so they do not fetch the same piece twice. The one
exception is the very end. When only pieces claimed by a helper are left, the lead
downloads those too instead of idling, and uses whichever copy arrives first.

Control messages are encrypted. Piece contents are sent in the clear, and
verified against a hash that arrived in an encrypted message.

## Changing networks

Connections do not always fail when a network goes away. They can hang until a
timeout, and meanwhile the machine would claim to be working on those pieces.
braid watches the list of network connections and starts over with fresh ones as
soon as an address disappears.

## Disk

- The output file is sparse and written by position, so there is no final join
  step. On Windows it is explicitly marked sparse: otherwise NTFS zero-fills
  everything before a write near the end of the file.
- Progress is saved only after the data it describes has been flushed, so a
  crash can lose recent pieces but never records a piece that is not on disk.

## Not included

- Site-specific link extraction. braid takes direct links.
- Coordination over the internet through a third-party relay.
