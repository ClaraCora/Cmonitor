"""Render the dedicated HTTP vhost's server-level include after verifying its current package."""
import argparse
import hashlib
import json
from pathlib import Path
import re
from urllib.parse import urlsplit


def render(manifest, packages, node, port):
    release = json.loads(manifest.read_text())
    url = urlsplit(release["url"])
    match = re.fullmatch(r"/offline/(v[0-9]+\.[0-9]+\.[0-9]+)/cmonitor-agent-offline\.tar\.gz", url.path)
    if url.scheme != "http" or not match or url.query or url.fragment or not (node > 0 and 0 < port < 65536):
        raise ValueError("invalid offline release URL, node or upstream")
    archive = packages / match[1] / "cmonitor-agent-offline.tar.gz"
    if not re.fullmatch(r"/[A-Za-z0-9_./-]+", str(archive)) or archive.resolve() != archive:
        raise ValueError("invalid package path")
    with archive.open("rb") as stream:
        digest = hashlib.sha256()
        for block in iter(lambda: stream.read(65536), b""):
            digest.update(block)
    if digest.hexdigest() != release["sha256"]:
        raise ValueError("offline archive does not match trusted release manifest")
    pattern = url.path.replace(".", "[.]")
    return f"""# Generated from the local offline release manifest.
if ($request_uri !~ ^(?:/api/agent/ws|{pattern})$) {{ return 404; }}
location = {url.path} {{
    limit_except GET {{ deny all; }}
    max_ranges 1;
    alias {archive};
    default_type application/octet-stream;
}}
location = /api/agent/ws {{
    if ($request_method != GET) {{ return 405; }}
    if ($http_upgrade !~* ^websocket$) {{ return 400; }}
    proxy_pass http://127.0.0.1:{port};
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto http;
    proxy_set_header X-Cmonitor-Offline-Node {node};
    proxy_set_header Authorization $http_authorization;
    proxy_set_header Upgrade websocket;
    proxy_set_header Connection upgrade;
    proxy_buffering off;
    proxy_read_timeout 1h;
    proxy_send_timeout 1h;
}}"""


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--packages", type=Path, required=True)
    parser.add_argument("--node", type=int, required=True)
    parser.add_argument("--hub-port", type=int, required=True)
    args = parser.parse_args()
    print(render(args.manifest, args.packages, args.node, args.hub_port))

