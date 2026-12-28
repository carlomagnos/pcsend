# Test on two real PCs

The automated tests simulate two PCs on one machine. They cannot check discovery, the firewall, Tailscale or real network speed. This takes about 10 minutes.

1. Copy the same `pcsend.exe`, `send.exe` and `pcsend-open.exe` to one folder on each PC.
2. Open `pcsend` on both. Press `s`, choose **Allow in the firewall** and approve it.
   - [ ] Settings shows no yellow warning.
3. Press `p` on both, and type the code of one on the other.
   - [ ] They find each other without an IP address, and both show **online, local network**.
4. Send a photo and a folder each way.
   - [ ] They are in `Downloads`, and sending them again says they are already there.
5. Send a file of 5 GB or more and note the speed. Gigabit Ethernet should reach about 110 MB/s.
6. Send another large file, and unplug the network halfway. Plug it in and send once more.
   - [ ] It continues where it stopped.
7. Turn on **Right-click menu in Explorer**, select several files, right-click and choose **Send with pcsend**.
   - [ ] One pcsend window comes to the front with all of them chosen.
8. Close pcsend on one PC.
   - [ ] The other says that it disconnected.
9. With Tailscale on both and the PCs on different networks, pair with the Tailscale address (press `Tab` to type it).
   - [ ] They show **online, Tailscale**, and a file arrives.

If either PC has another firewall, such as simplewall, allow `pcsend.exe` there too. If a VPN is on, allow local network sharing in it.
