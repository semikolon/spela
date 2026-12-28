#!/usr/bin/env python3
"""spela's Apple TV helper: report what is playing, and open an app.

  appletv.py watch --server http://127.0.0.1:7890     (spela starts this itself)
  appletv.py open --app se.svtplay.mobil [--url URL]

Needs pyatv and an Apple TV paired once with `atvremote wizard`. In spela's
config: appletv_helper = ["python3", "/path/to/helpers/appletv.py"]
Options --lib DIR (a folder holding pyatv) and --atv NAME come before the command.
"""
import argparse
import asyncio
import json
import os
import sys
import threading
import urllib.request


async def connect(pyatv, name):
    loop = asyncio.get_running_loop()
    from pyatv.storage.file_storage import FileStorage

    storage = FileStorage.default_storage(loop)
    await storage.load()
    found = await pyatv.scan(loop, timeout=5, storage=storage)
    paired = [
        c for c in found
        if (not name or c.name == name)
        and (s := c.get_service(pyatv.const.Protocol.Companion)) is not None and s.credentials
    ]
    if not paired:
        raise RuntimeError("no paired Apple TV found (pair with: atvremote wizard)")
    return await pyatv.connect(paired[0], loop, storage=storage)


async def now_playing(atv, const):
    playing = await atv.metadata.playing()
    app = atv.metadata.app
    title = (getattr(playing, "series_name", None) or playing.title or "").strip()
    if not title or app is None or playing.media_type == const.MediaType.Music:
        return None
    return {
        "title": title,
        "app": app.identifier or "",
        "app_name": app.name or "",
        "season": getattr(playing, "season_number", None),
        "episode": getattr(playing, "episode_number", None),
        "position": playing.position,
        "duration": playing.total_time,
        "playing": playing.device_state == const.DeviceState.Playing,
    }


def post(server, body):
    request = urllib.request.Request(
        server + "/streaming/report", data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    urllib.request.urlopen(request, timeout=10).read()


async def watch(pyatv, args):
    unreachable = 0
    # spela holds our input open; its end means spela is gone, however it went.
    # Left running, the helper keeps spela's log file open and blocks a restart.
    threading.Thread(target=lambda: (sys.stdin.buffer.read(), os._exit(0)), daemon=True).start()
    while unreachable < 10:  # spela is gone: stop, it starts a new helper
        # One connection per check: a kept one drops within seconds
        # ("metadata is blocked"), losing about every other reading.
        atv = None
        try:
            atv = await connect(pyatv, args.atv)
            report = await now_playing(atv, pyatv.const)
        except Exception as e:  # the Apple TV sleeps, restarts, moves
            print("apple tv:", e, file=sys.stderr, flush=True)
            report = None
        finally:
            if atv:
                atv.close()
        try:
            post(args.server, report or {"title": ""})
            unreachable = 0
        except OSError as e:
            unreachable += 1
            print("spela:", e, file=sys.stderr, flush=True)
        await asyncio.sleep(30)


async def open_app(pyatv, args):
    atv = await connect(pyatv, args.atv)
    try:
        if atv.power.power_state != pyatv.const.PowerState.On:
            await atv.power.turn_on()
            await asyncio.sleep(2)
        await atv.apps.launch_app(args.url or args.app)
    finally:
        atv.close()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--lib", help="folder holding the pyatv package")
    p.add_argument("--atv", default="", help="Apple TV name, when there are several")
    sub = p.add_subparsers(dest="command", required=True)
    w = sub.add_parser("watch")
    w.add_argument("--server", required=True)
    o = sub.add_parser("open")
    o.add_argument("--app", required=True)
    o.add_argument("--url", default="")
    args = p.parse_args()
    if args.lib:
        sys.path.insert(0, args.lib)
    import pyatv
    import pyatv.const

    asyncio.run(watch(pyatv, args) if args.command == "watch" else open_app(pyatv, args))


if __name__ == "__main__":
    main()
