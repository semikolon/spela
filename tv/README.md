# spela on a TV

The web remote has a TV mode (arrow keys, OK, Back): on a Samsung or LG TV by itself, elsewhere with `?tv=1`.
`tizen/` is a Samsung TV app that opens it full screen. **It has not yet been run on a TV.**

1. On the computer running spela: allow port 7890 from the home network through its firewall.
2. Set that computer's address in `tizen/index.html`.
3. On the TV: open Apps, type 12345, turn Developer mode on, enter the IP of the computer you install from, restart the TV.
4. Install Tizen Studio with Tizen SDK tools, TV Extensions and the Samsung Certificate Extension.
5. In Device Manager add the TV (port 26101) and connect. In Certificate Manager create a Samsung TV profile
   (needs a free Samsung account), then right-click the TV: Permit to install applications.
6. `tizen build-web -- tizen`, `tizen package -t wgt -s PROFILE -- tizen/.buildResult`,
   `tizen install -n spela.wgt -t TVNAME -- tizen/.buildResult`

Not checked: that the TV plays spela's stream and shows subtitles in the page.
