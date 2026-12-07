#!/usr/bin/env python3
"""Read or save a Dressing Room slot using the core's Minecraft service session."""

import argparse
import json
import os
from pathlib import Path
import re
import tempfile
import urllib.error
import urllib.parse
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, message, headers, target):
        # Keep the account token on the endpoint returned by service discovery.
        raise RuntimeError("The Persona service redirected the request; nothing was retried.")


def write_private(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=".persona-")
    try:
        with os.fdopen(fd, "w") as stream:
            json.dump(value, stream, indent=2)
            stream.write("\n")
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session", type=Path, required=True,
                        help="owner-only copy of auth.json.join-auth-v1 from the signed-in core")
    parser.add_argument("--output", type=Path, required=True, help="private profile export")
    parser.add_argument("--slot", type=int, choices=range(1, 6), default=1)
    parser.add_argument("--save", type=Path,
                        help="save a versioned personaCollection JSON document to this slot")
    args = parser.parse_args()
    if args.output.resolve() in {args.session.resolve(), args.save.resolve() if args.save else None}:
        raise ValueError("The output must be separate from the session and appearance input.")
    session = json.loads(args.session.read_text())
    authorization = session["service_token"]["authorizationHeader"]
    contract = Path(__file__).resolve().parents[2] / "core/internal/bridgecontract/contract.go"
    version = re.search(r'GameVersion = "([^"]+)"', contract.read_text()).group(1)
    opener = urllib.request.build_opener(NoRedirect())

    def request(url, method="GET", data=None, authenticated=True):
        headers = {"Accept": "application/json", "User-Agent": "libhttpclient/1.0.0.0"}
        if authenticated:
            headers["Authorization"] = authorization
        if data is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, method=method, headers=headers,
                                     data=None if data is None else json.dumps(data).encode())
        try:
            with opener.open(req) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            if error.code == 401:
                raise RuntimeError("The service session expired. Refresh it through the signed-in core.") from None
            raise RuntimeError(f"Persona request failed with HTTP {error.code}; read the slot before retrying a save.") from None

    discovery = request("https://client.discovery.minecraft-services.net/api/v1.0/discovery/"
                        "MinecraftPE/builds/" + urllib.parse.quote(version), authenticated=False)
    endpoint = discovery["result"]["serviceEnvironments"]["persona"]["prod"]["serviceUri"].rstrip("/")
    parsed = urllib.parse.urlsplit(endpoint)
    if (parsed.scheme != "https" or not parsed.hostname
            or not parsed.hostname.endswith(".minecraft-services.net")
            or parsed.username or parsed.password or parsed.query or parsed.fragment):
        raise ValueError("Discovery returned an unexpected Persona endpoint.")
    slot = f"personaProfile{args.slot}"
    retrieve = endpoint + "/api/v1.0/appearance/retrieve?" + urllib.parse.urlencode({"profilenames": slot})
    before = request(retrieve)
    if args.save:
        appearance = json.loads(args.save.read_text())
        if (not isinstance(appearance, dict) or not isinstance(appearance.get("version"), str)
                or not isinstance(appearance.get("personaCollection"), dict)
                or not isinstance(appearance["personaCollection"].get("universalApp"), list)):
            raise ValueError("Expected version and personaCollection.universalApp from a Persona appearance.")
        backup = args.output.with_name(args.output.name + f'.before-v{before["profileVersion"]}.json')
        if backup.exists():
            raise ValueError(f"A backup already exists at {backup}; choose a new output path.")
        write_private(backup, before)
        request(endpoint + "/api/v1.0/appearance", "PUT", {
            "appearanceObjects": [{"profileName": slot, "personaAppearance": appearance}],
        })
    after = request(retrieve) if args.save else before
    write_private(args.output, after)
    if args.save:
        saved = next((item for item in after["result"] if item.get("slotname") == slot), None)
        if (not saved or not saved.get("profileHash")
                or saved.get("personaCollection") != appearance["personaCollection"]
                or saved.get("version") != appearance["version"]):
            raise RuntimeError("The save was acknowledged but readback differs; the response was retained.")
    print(f'{slot}: {len(after["result"])} saved appearance(s), account revision {after["profileVersion"]}.')
    print("This manages account storage. Equipping Persona appearances in-game is not implemented yet.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        raise SystemExit(str(error)) from None
