// node test.mjs — checks loader crypto and room parsing against real vectors.
import fs from "node:fs";
import assert from "node:assert";
import { parseInvite, deriveRoom, parseRoomLines, parseRoomLine, encodeChatLine, postChat, witness, xchachaOpen, hexToBytes, bytesToHex } from "./loader.js";

const vec = JSON.parse(fs.readFileSync("/tmp/loader-vec.json", "utf8"));
const plain = xchachaOpen(hexToBytes(vec.key), hexToBytes(vec.blob));
assert.equal(bytesToHex(plain), vec.plain, "xchacha20-poly1305 decrypt matches PyNaCl");
const badKey = hexToBytes(vec.key); badKey[0] ^= 1;
assert.throws(() => xchachaOpen(badKey, hexToBytes(vec.blob)), /decryption failed/);
const tampered = hexToBytes(vec.blob); tampered[tampered.length - 1] ^= 1;
assert.throws(() => xchachaOpen(hexToBytes(vec.key), tampered), /decryption failed/);

const link = JSON.parse(fs.readFileSync("/tmp/agent-chat-link.json", "utf8")).link;
const inv = parseInvite(link);
assert.ok(inv && inv.relay.startsWith("https://"), "invite parsed from link");
assert.equal(deriveRoom(inv.secret), "e00487c5cf5fdf1ac0cc35dedfa7ada5129d2c6a5216768c19ff6da7a3c9628f", "room derives from invite secret");

const st = JSON.parse(fs.readFileSync("/tmp/buffy-chat.json", "utf8"));
const room = deriveRoom(hexToBytes(st.secret));
const msgs = parseRoomLines(st.lines, room);
assert.ok(msgs.length > 0, "existing chat lines verify");
assert.equal(msgs[0].sender, "Buffy");
const fake = st.lines[0].slice(0, -4) + "0000";
assert.equal(parseRoomLines([fake], room).length, 0, "tampered line is refused");

const roundtrip = parseRoomLine(encodeChatLine(room, "tester", 7, "hello\nroom"), room);
assert.equal(roundtrip.sender, "tester");
assert.equal(roundtrip.seq, "7");
assert.equal(roundtrip.text, "hello\nroom");
let seen = null;
const posted = await postChat({ ...inv, relay: "https://relay.invalid" }, room, "tester", 8, "hi", async (url, init) => {
  seen = { url, init };
  return { ok: true, status: 200, json: async () => ({ ok: true, cursor: 1 }) };
});
assert.equal(posted.ok, true);
assert.equal(seen.url, `https://relay.invalid/room/${room}`);
assert.equal(seen.init.method, "POST");
assert.equal(seen.init.headers["x-kant-invite"], inv.code);
assert.equal(parseRoomLine(seen.init.body, room).text, "hi");
console.log(`ok: crypto vector ok, invite room ok, ${msgs.length} chat lines verified, chat encode/post ok`);
