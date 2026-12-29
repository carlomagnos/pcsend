# pcsend on the web

Open the page on two devices, scan the QR code or type the code, and send files. Nothing to install.

- `src/lobby.js` runs on Cloudflare. It gives out codes and passes connection details between two devices. It never sees files or their names.
- `public/link.js` is the connection between two devices (WebRTC, encrypted by the browser), `public/save.js` writes what arrives to disk, and `public/app.js` is the page.
- Pairings end when the page is closed. A code works once, for 2 minutes. After 10 wrong codes in a minute, an address has to wait.
- Both devices need internet to find each other, and usually the same Wi-Fi. There is no relay for networks that block direct connections.
- The devices trust the lobby to connect the right two. Whoever controls it could connect themselves instead.

`npm install`, then `npm run dev` opens it on this PC. `npm test` pairs two browsers and compares every byte. `BIG_MB` sets the size of its big file.
