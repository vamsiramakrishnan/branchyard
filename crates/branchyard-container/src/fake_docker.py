#!/usr/bin/python3
"""A stateful Docker command double. Only the guest shell runs real processes."""

import json
import os
from pathlib import Path
import sys

native = globals().get("native_fixture")
root = native.root if native else Path(__file__).parent
runtime_id = (root / "runtime-id").read_text() if (root / "runtime-id").is_file() else "c" * 64
args = sys.argv[1:]
with (root / "calls.jsonl").open("a") as log:
    log.write(json.dumps(args) + "\n")
assert args[:2] == ["--host", "unix:///var/run/docker.sock"]
args = args[2:]
path = root / "docker.json"
state = json.loads(path.read_text()) if path.exists() else {}
mode = (root / "mode").read_text() if (root / "mode").exists() else ""


def save():
    path.write_text(json.dumps(state))


def value(flag):
    return args[args.index(flag) + 1]


if args[0] == "info":
    print(json.dumps({"ID": "other" if mode == "daemon" else "daemon-one",
                      "OSType": "linux", "MemoryLimit": mode != "no-memory",
                      "CpuCfsQuota": True,
                      "Runtimes": {} if mode == "no-runtime" else {"runsc": {}, "runc": {}}}))
elif args[:2] == ["image", "inspect"]:
    volumes = {"/other": {}} if mode == "image-volume" else None
    print(json.dumps([{"Id": "sha256:" + "b" * 64, "RepoDigests": [args[2]], "Config": {"Volumes": volumes}}]))
elif args[:2] == ["container", "ls"]:
    if "container" in state:
        print(state["container"]["Id"])
elif args[:2] == ["container", "inspect"]:
    current = json.loads(json.dumps(state["container"]))
    if mode == "runtime":
        current["HostConfig"]["Runtime"] = "runc"
    elif mode == "memory":
        current["HostConfig"]["Memory"] = 0
    elif mode == "owner":
        current["Config"]["Labels"]["io.branchyard.owner"] = "foreign"
    elif mode == "replaced":
        current["Id"] = "f" * 64
    elif mode == "mount":
        current["Mounts"][0]["Type"] = "bind"
    elif mode == "privileged":
        current["HostConfig"]["Privileged"] = True
    elif mode == "network":
        current["NetworkSettings"]["Networks"]["foreign"] = {}
    elif mode == "shm-drift":
        current["HostConfig"]["ShmSize"] += 4096
    elif mode == "volume-target":
        current["Mounts"][1]["Destination"] = "/workspace"
    print(json.dumps([current]))
elif args[:2] == ["container", "create"]:
    assert "container" not in state
    labels = dict(args[i + 1].split("=", 1) for i, arg in enumerate(args) if arg == "--label")
    tmpfs = dict(args[i + 1].split(":", 1) for i, arg in enumerate(args) if arg == "--tmpfs")
    targets = [args[i + 1].removeprefix("type=volume,destination=") for i, arg in enumerate(args) if arg == "--mount"]
    mounts = [{"Type": "volume", "Target": target} for target in targets]
    state["container"] = {
        "Id": runtime_id, "Name": "/" + value("--name"), "Image": "sha256:" + "b" * 64,
        "Config": {"Labels": labels, "Image": args[-3], "User": value("--user"),
                   "WorkingDir": value("--workdir"), "Entrypoint": [value("--entrypoint")], "Cmd": args[-2:]},
        "State": {"Running": False},
        "NetworkSettings": {"Networks": {value("--network"): {}}},
        "HostConfig": {"Runtime": value("--runtime"), "NetworkMode": value("--network"),
                       "Privileged": False, "ReadonlyRootfs": "--read-only" in args,
                       "PidMode": "", "IpcMode": value("--ipc"), "UTSMode": "",
                       "CgroupnsMode": value("--cgroupns"), "NanoCpus": int(value("--cpus")) * 1000000000,
                       "Memory": int(value("--memory")), "MemorySwap": int(value("--memory-swap")),
                       "PidsLimit": int(value("--pids-limit")), "CapDrop": [value("--cap-drop")],
                       "SecurityOpt": [value("--security-opt")], "Mounts": mounts,
                       "Tmpfs": tmpfs, "ShmSize": int(value("--shm-size")) if "--shm-size" in args else 67108864},
        "Mounts": [{"Type": "volume", "Driver": "local", "RW": True,
                    "Name": letter * 64, "Destination": target}
                   for letter, target in zip("def", targets)]}
    state["volumes"] = [mount["Name"] for mount in state["container"]["Mounts"]]
    save()
    if mode == "create-gap":
        sys.exit(1)
    print(runtime_id)
elif args[:2] == ["container", "start"]:
    assert args[-1] == state["container"]["Id"]
    if mode == "start-fail":
        sys.exit(1)
    state["container"]["State"]["Running"] = True
    save()
elif args[:2] == ["container", "exec"]:
    assert runtime_id in args
    command = args[args.index(runtime_id) + 1:]
    if command[:4] == ["stat", "-f", "-c", "%t %S %b"]:
        host = state["container"]["HostConfig"]
        for target in command[4:]:
            size = host["ShmSize"] if target == "/dev/shm" else int(
                host["Tmpfs"][target].split("size=")[1].split(",")[0])
            blocks = size // 4096
            print("1021994 4096", blocks + (mode == "ignored-tmpfs"))
        sys.exit(0)
    if "--interactive" not in args:
        sys.exit(1 if mode == "ready-fail" else 0)
    if mode == "exec-credentials":
        print("registry password=private-credential-must-not-escape", file=sys.stderr)
        sys.exit(1)
    home = root / "home"
    home.mkdir(exist_ok=True)
    os.environ["HOME"] = str(home)
    if native:
        command = native.translate(command)
    os.execvp(command[0], command)
elif args[:2] == ["container", "stop"]:
    assert args[-1] == state["container"]["Id"]
    state["container"]["State"]["Running"] = False
    save()
elif args[:2] == ["container", "rm"]:
    assert args[-1] == state["container"]["Id"]
    assert "--force" in args and "--volumes" in args
    if mode == "delete-fail":
        sys.exit(1)
    del state["container"]
    if mode != "volume-leak":
        state["volumes"] = []
    save()
elif args[:2] == ["volume", "ls"]:
    name = value("--filter").removeprefix("name=^").removesuffix("$")
    if name in state.get("volumes", []):
        print(name)
else:
    raise AssertionError(args)
