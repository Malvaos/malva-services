#!/usr/bin/env python3
"""A fake `pactl` for the audiod tests: a sound server kept in a JSON file (FAKE_PACTL_STATE), answering in the format of
`pactl --format=json` of PulseAudio 16 / pipewire-pulse, including its oddities. Every change appends an "Event" line to
<state>.events, which `pactl subscribe` prints."""
import json, os, sys, time

STATE = os.environ["FAKE_PACTL_STATE"]
EVENTS = STATE + ".events"

def load():
    with open(STATE) as f:
        return json.load(f)

def save(st):
    tmp = STATE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(st, f)
    os.replace(tmp, STATE)

def event(kind, idx):
    with open(EVENTS, "a") as f:
        f.write(f"Event 'change' on {kind} #{idx}\n")

def vol(pct, channels):
    return {c: {"value": int(pct * 65536 / 100), "value_percent": f"{pct}%", "db": "0.00 dB"} for c in channels}

def device(d, source=False):
    ports = []
    for p in d.get("ports", []):
        q = {"name": p["name"], "description": p["description"], "type": p["type"], "priority": 1000, "availability": p["availability"]}
        if p["availability"] == "not available":
            q["availability group"] = "Legacy 1"  # the key has a space in it, as the real one does
        ports.append(q)
    out = {
        "index": d["index"], "state": d.get("state", "RUNNING"), "name": d["name"], "description": d["description"],
        "driver": "PipeWire", "mute": d["mute"], "volume": vol(d["volume"], ["front-left", "front-right"]),
        "balance": 0.0, "properties": {"device.form_factor": d.get("form_factor", ""), "device.bus": d.get("bus", "")},
        "ports": ports, "active_port": d.get("active_port", ""),
    }
    return out

def main():
    args = sys.argv[1:]
    fmt_json = False
    rest = []
    i = 0
    while i < len(args):
        if args[i] == "--server":
            i += 2
            continue
        if args[i] == "--format=json":
            fmt_json = True
        else:
            rest.append(args[i])
        i += 1
    st = load()
    if st.get("down"):
        print("Connection failure: Connection refused", file=sys.stderr)
        sys.exit(1)
    if fmt_json and st.get("too_old"):
        print("pactl: unrecognized option '--format=json'", file=sys.stderr)
        sys.exit(1)
    if not rest:
        sys.exit(2)
    cmd = rest[0]

    if cmd == "info" and fmt_json:
        print(json.dumps({"user_name": "u", "server_name": st["server"], "default_sink_name": st["default_sink"], "default_source_name": st["default_source"]}))
    elif cmd == "list" and fmt_json:
        what = rest[1]
        if what == "sinks":
            print(json.dumps([device(d) for d in st["sinks"]]))
        elif what == "sources":
            mons = [{"index": 900 + d["index"], "name": d["name"] + ".monitor", "description": "Monitor of " + d["description"], "mute": False, "volume": {}, "monitor_of_sink": d["index"], "properties": {"device.class": "monitor"}, "ports": [], "active_port": ""} for d in st["sinks"]]
            print(json.dumps(mons + [device(d, True) for d in st["sources"]]))
        elif what == "sink-inputs":
            print(json.dumps([{"index": x["index"], "sink": x["sink"], "corked": x.get("corked", False), "mute": x["mute"], "volume": vol(x["volume"], ["front-left", "front-right"]),
                               "properties": {"application.name": x["app"], "application.process.binary": x["binary"], "application.icon_name": x.get("icon", ""), "media.name": x.get("media", "Playback")}} for x in st["inputs"]]))
        else:
            sys.exit(2)
    elif cmd == "subscribe":
        pos = os.path.getsize(EVENTS) if os.path.exists(EVENTS) else 0
        while True:
            if load().get("down"):
                sys.exit(1)
            if os.path.exists(EVENTS) and os.path.getsize(EVENTS) > pos:
                with open(EVENTS) as f:
                    f.seek(pos)
                    data = f.read()
                    pos = f.tell()
                sys.stdout.write(data)
                sys.stdout.flush()
            time.sleep(0.03)
    else:
        mutate(st, cmd, rest[1:])

def find(st, key, ident):
    for d in st[key]:
        if str(d["index"]) == ident or d["name"] == ident:
            return d
    print(f"Failure: No such entity", file=sys.stderr)
    sys.exit(1)

def pct(s):
    return int(s.rstrip("%"))

def mutate(st, cmd, a):
    if cmd in ("set-sink-volume", "set-source-volume"):
        key = "sinks" if "sink" in cmd else "sources"
        d = find(st, key, a[0]); d["volume"] = pct(a[1]); event("sink" if key == "sinks" else "source", d["index"])
    elif cmd in ("set-sink-mute", "set-source-mute"):
        key = "sinks" if "sink" in cmd else "sources"
        d = find(st, key, a[0]); d["mute"] = (not d["mute"]) if a[1] == "toggle" else a[1] == "1"; event("sink" if key == "sinks" else "source", d["index"])
    elif cmd == "set-default-sink":
        d = find(st, "sinks", a[0]); st["default_sink"] = d["name"]; event("server", 0)
    elif cmd == "set-default-source":
        d = find(st, "sources", a[0]); st["default_source"] = d["name"]; event("server", 0)
    elif cmd == "set-sink-port":
        d = find(st, "sinks", a[0])
        if not any(p["name"] == a[1] for p in d["ports"]):
            print("Failure: No such entity", file=sys.stderr); sys.exit(1)
        d["active_port"] = a[1]; event("sink", d["index"])
    elif cmd == "set-sink-input-volume":
        x = find(st, "inputs", a[0]); x["volume"] = pct(a[1]); event("sink-input", x["index"])
    elif cmd == "set-sink-input-mute":
        x = find(st, "inputs", a[0]); x["mute"] = (not x["mute"]) if a[1] == "toggle" else a[1] == "1"; event("sink-input", x["index"])
    elif cmd == "move-sink-input":
        x = find(st, "inputs", a[0]); x["sink"] = find(st, "sinks", a[1])["index"]; event("sink-input", x["index"])
    else:
        print(f"pactl: unknown command {cmd}", file=sys.stderr); sys.exit(2)
    st.setdefault("calls", []).append([cmd] + a)
    save(st)

main()
