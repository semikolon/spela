# spela on a TV

The web remote has a TV mode (arrow keys, OK, Back): on a Samsung or LG TV by itself, elsewhere with `?tv=1`.
`tizen/` is a Samsung TV app that opens it full screen. **It has not yet been run on a TV.**

1. On the computer running spela: allow port 7890 from the home network through its firewall.
2. Set that computer's address in `tizen/index.html`.
3. On the TV: open Apps, type 12345, turn Developer mode on, enter the IP of the computer you install from, restart the TV.
4. On that computer: install Tizen Studio with the TV extension, create a certificate (needs a free Samsung account),
   then package and install:
   `tizen build-web -- tizen && tizen package -t wgt -- tizen/.buildResult && tizen install -n spela.wgt -- tizen/.buildResult`

Not checked: that the TV plays spela's stream and shows subtitles in the page.
