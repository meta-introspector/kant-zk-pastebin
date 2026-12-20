# ipfs-loader — minimal loader for encrypted IPFS content in a Kant channel

The loader is one HTML page and one plain JavaScript module. It reads a Kant
room invite from the URL fragment, fetches the room chat from the relay, and
automatically decrypts the latest version of each file named by a `KZPUB1`
key-share message in the browser. It is a chat page: users can send messages
and download files without pressing any load or decode buttons.

The invite never goes to a server. The browser sends only the room hash (the
witness of the room secret) to the relay and a CID to the IPFS gateway. When
posting chat, the owner invite rides in the `x-kant-invite` header so the relay
does not rate-limit the room owner; the message line still carries its own
witness.

## URL

```
https://ipfs-public.jmikedupont2.workers.dev/loader#<kzinvite code>
```

The invite is the part after `#` of a Kant room link
(`https://.../pastebin/rooms#6b7a696e76697465:<relay>:<secret>:<peer>`).
It carries the relay URL, the 32-byte room secret, and the peer name.

## Page layout and profile

The page is chat first:

1. **Welcome card** (first visit only): explains the room and asks the user to
   create a profile. On the first visit the loader gives a random temporary
   name (`guest-<word>-<word>-<NN>`) and saves it in a local cookie
   `kz_profile` (`path=/; SameSite=Lax; max-age=1 year`). The user can create
   a profile name or keep the temporary name. A profile name is saved in the
   same cookie; the header chip shows the name and a button to change it.
   A guest profile gets a `Create profile` button in the chip.
2. **Chat**: the main card at the top of the page, with a tall message area and
   the send form. The sender name comes from the profile.
3. **Filing folder**: a collapsible folder that lists the current files as rows
   (name, size, sender). A row decodes on first open; the CID, sha256,
   preview, download link and wasm run output are inside the row.
4. **Web site**: the room site view iframe, when the room has an HTML page.
   A `Room details` line holds the room id and relay URL.

The welcome card and the cookie stay in the browser. No profile data is sent
anywhere except the sender name carried in chat messages the user sends.

## How it works

1. `parseInvite` decodes the `kzinvite` envelope from the URL fragment.
2. `deriveRoom(secret)` computes the room id: four salted FNV-1a rounds.
3. The loader fetches `{relay}/room/{room}?cursor=0` and checks every line
   (`kzchat`/`kzat`) against its own witness before it accepts it.
4. Messages whose text starts with `KZPUB1 ` give `{cid, key, name, mime,
   size, sha256, cipher_sha256, url}`.
5. On page load (and whenever a new file record arrives) the loader shows every
   current file with its full CID and a download link, fetches its blob from
   IPFS/Cloudflare, checks the ciphertext sha256, decrypts
   `KZC1 || nonce(24) || ciphertext || tag(16)` with XChaCha20-Poly1305 (pure JS,
   no dependencies), checks the plaintext sha256, and only then shows or runs
   the content. Older versions of a file with the same name stay in chat
   history but are not decoded again.
6. A `.wasm` file is decoded automatically, instantiated with
   `WebAssembly.instantiate` in the browser, and run:
   - a ZOS plugin ABI module (`zos_plugin_init` / `zos_plugin_invoke`) is
     called for `detect`, `meta`, `content`, and `html`; each answer is shown,
     and HTML answers are previewed in a sandboxed iframe;
   - data-accessor modules (`html_ptr`, `meta_ptr`, `post_ptr`) are read;
   - the Kant kernel (`fnv_offset`, `fnv1a_step`, `u64_byte`, `hex_hi`,
     `hex_lo`) recomputes the room witness from the invite secret in wasm and
     checks it against the room id, plus a few sample calls.
   No plaintext module is stored on a server.
7. **Site view**: the loader decodes the latest version of every file in the
   room, hands the plaintext map to a service worker (`loader-sw.js`, scope
   `/v/`), and loads the entry HTML page (index.html if present, else the first
   HTML file) at `/v/<entry>` in an iframe. The service worker answers
   requests under `/v/` from the map with the right content type, so the page
   loads its relative scripts, styles, images and wasm like a normal site.
   The map lives only in the browser; nothing is stored on a server.
8. **Chat**: the page polls `{relay}/room/{room}?cursor=N&wait=20` and renders
   verified `kzchat` lines. The send form computes the next sequence number for
   the sender, signs a new line with the room witness, and POSTs it to
   `{relay}/room/{room}` with the invite in `x-kant-invite`. Polling adds remote
   messages and newly shared files as they arrive. Poll pacing follows the old
   chat room's `startPolling`: a busy room polls tightly, an idle room backs off
   from 4 s to 5 min with jitter, and failures back off to 15 s. Sending a line,
   returning to the tab, or coming back online wakes the loop immediately.

## Files

| File | Role |
|---|---|
| `loader.html` | page and styles (served at `/loader`; `/loader.html` redirects to `/loader`) |
| `loader.js` | crypto, invite/room parsing, UI (served at `/loader.js`) |
| `loader-sw.js` | service worker for the room site under `/v/` |
| `test.mjs` | node test against PyNaCl vectors and real chat lines |

## Deploy

The files are copied to `/mnt/data3/kant/ipfs-public/cf/assets/` and the
`ipfs-public` Worker serves `/loader`, `/loader.html`, and `/loader.js` from
its assets binding. The Worker verify/deploy path is
`ipfs-publish cloudflare <cid...>`.

## Test

```
node test.mjs
```

Checks: XChaCha20-Poly1305 decrypt equals a PyNaCl vector, a changed key or
tag is refused, the invite derives the expected room, real chat lines verify,
a tampered line is refused, and chat line encoding/parsing plus the POST
request shape round-trip.

## Limits

- Rooms on the relay expire after 6 hours of silence; republish the key
  shares or keep the room alive.
- The loader does not pin the blobs; it relies on the `ipfs-public` Worker
  (or the URL carried in the record).
- The site view needs a service worker: it works on HTTPS or localhost, not in
  a browser that blocks service workers. The site iframe keeps the same origin
  so the service worker can answer it; treat room code as you treat the room
  owner.
- XChaCha20-Poly1305 is implemented in plain JS for portability; the test
  pins it to PyNaCl.
