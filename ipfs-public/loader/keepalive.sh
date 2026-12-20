#!/bin/sh
# Keep the loader room alive on the Kant relay (rooms expire after 6 h of silence).
exec /home/mdupont/.local/bin/zos invoke kant-chat say '{"state":"/home/mdupont/.config/ipfs-loader/room.json","text":"loader room keepalive: the KZPUB1 keys above stay valid"}'
