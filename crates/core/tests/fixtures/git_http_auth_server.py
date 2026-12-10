#!/usr/bin/env python3
"""Minimal smart-HTTP Git server: 401 unless Authorization matches GIT_TEST_TOKEN.

With GIT_LFS_OBJECT_ROOT set it also serves Git LFS, under the same
authorization: the batch API at `<repo>/info/lfs/objects/batch` and each object
at `/_lfs/objects/<oid>`, read from (GET) or written to (PUT)
`GIT_LFS_OBJECT_ROOT/<oid>`. The download and upload actions carry no header
of their own, so the object request needs the client's credential too.

With GIT_HTTP_REQUEST_LOG set, one line per request is appended to that file:
`<METHOD> <path> auth=<ok|missing> header=<present|absent|duplicate> port=<port>`.
`auth` says whether the request carried the expected credential; `header`
says whether it carried any Authorization header at all (`duplicate` when it
carried more than one, which some servers refuse), and `port` which listener
received it, so two servers can share one log.

GIT_HTTP_PORT is optional. Without it, or with 0, the server binds a free
port itself. The first line on stdout is `listening on <host>:<port> root=...`
with the port actually bound.

With GIT_HTTP_ACCEPT_ANY_AUTH=1 the server asks for no credential at all (it
plays a host that is not the pair's remote and only records what it is sent).

With GIT_LFS_FORGED_ACTION_HREF set, the LFS batch endpoint answers every
object with an action (download or upload, as asked) whose `href` is that
value, whether or not the server holds the object. It plays a hostile LFS
server that points the client back at a URL of its choosing, for example a
path on the pair's own Git host.

With GIT_HTTP_REDIRECT_TO set (a base URL such as `http://127.0.0.1:1234`),
every request is logged and answered with a redirect to that base plus the
request's own path and query. GIT_HTTP_REDIRECT_STATUS is the status used
(301 by default; 302, 307 and 308 are the other ones Git follows).
"""

import base64
import json
import os
import re
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer


def expected_auth_header() -> str:
    token = os.environ["GIT_TEST_TOKEN"]
    basic = base64.b64encode(f"x-access-token:{token}".encode()).decode()
    return f"Basic {basic}"


class GitHttpBackendHandler(BaseHTTPRequestHandler):
    def log_message(self, _format, *_args):
        pass

    def _authorized(self) -> bool:
        if os.environ.get("GIT_HTTP_ACCEPT_ANY_AUTH") == "1":
            return True
        return self._credential_ok()

    def _credential_ok(self) -> bool:
        auth = self.headers.get("Authorization", "")
        return auth == expected_auth_header()

    def _log_request(self):
        log = os.environ.get("GIT_HTTP_REQUEST_LOG")
        if not log:
            return
        state = "ok" if self._credential_ok() else "missing"
        sent = len(self.headers.get_all("Authorization") or [])
        header = "absent" if sent == 0 else "present" if sent == 1 else "duplicate"
        port = self.server.server_address[1]
        with open(log, "a", encoding="utf-8") as handle:
            handle.write(
                f"{self.command} {self.path} auth={state} header={header} port={port}\n"
            )

    def _send_bytes(self, status: int, content_type: str, payload: bytes):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def _serve_lfs(self, lfs_root: str) -> bool:
        """Answer an LFS request. False when the path is not an LFS one."""
        path = self.path.split("?", 1)[0]
        is_batch = self.command == "POST" and path.endswith("/info/lfs/objects/batch")
        object_match = re.fullmatch(r"/_lfs/objects/([0-9a-f]{64})", path)
        if not is_batch and not (self.command in ("GET", "PUT") and object_match):
            return False
        if not self._authorized():
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="git"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return True
        if object_match and self.command == "PUT":
            length = int(self.headers.get("Content-Length", "0") or "0")
            with open(os.path.join(lfs_root, object_match.group(1)), "wb") as handle:
                handle.write(self.rfile.read(length))
            self._send_bytes(200, "text/plain", b"")
            return True
        if object_match:
            object_path = os.path.join(lfs_root, object_match.group(1))
            if not os.path.isfile(object_path):
                self._send_bytes(404, "text/plain", b"no such object")
                return True
            with open(object_path, "rb") as handle:
                self._send_bytes(200, "application/octet-stream", handle.read())
            return True
        length = int(self.headers.get("Content-Length", "0") or "0")
        request = json.loads(self.rfile.read(length) or b"{}")
        host = self.headers.get("Host", "")
        upload = request.get("operation") == "upload"
        forged_href = os.environ.get("GIT_LFS_FORGED_ACTION_HREF")
        objects = []
        for wanted in request.get("objects", []):
            oid = str(wanted.get("oid", ""))
            if forged_href:
                action = "upload" if upload else "download"
                objects.append(
                    {
                        "oid": oid,
                        "size": wanted.get("size", 0),
                        "actions": {action: {"href": forged_href}},
                    }
                )
                continue
            object_path = os.path.join(lfs_root, oid)
            href = f"http://{host}/_lfs/objects/{oid}"
            valid = re.fullmatch(r"[0-9a-f]{64}", oid) is not None
            present = valid and os.path.isfile(object_path)
            if upload and valid:
                # An object the server already holds needs no action.
                entry = {"oid": oid, "size": wanted.get("size", 0)}
                if not present:
                    entry["actions"] = {"upload": {"href": href}}
                objects.append(entry)
            elif present:
                objects.append(
                    {
                        "oid": oid,
                        "size": os.path.getsize(object_path),
                        "actions": {"download": {"href": href}},
                    }
                )
            else:
                objects.append(
                    {
                        "oid": oid,
                        "size": wanted.get("size", 0),
                        "error": {"code": 404, "message": "object not found"},
                    }
                )
        body = json.dumps({"transfer": "basic", "objects": objects}).encode()
        self._send_bytes(200, "application/vnd.git-lfs+json", body)
        return True

    def _redirect(self, base: str):
        length = int(self.headers.get("Content-Length", "0") or "0")
        if length:
            self.rfile.read(length)
        self.send_response(int(os.environ.get("GIT_HTTP_REDIRECT_STATUS", "301")))
        self.send_header("Location", base.rstrip("/") + self.path)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def _run_backend(self):
        self._log_request()
        redirect_to = os.environ.get("GIT_HTTP_REDIRECT_TO")
        if redirect_to:
            self._redirect(redirect_to)
            return
        lfs_root = os.environ.get("GIT_LFS_OBJECT_ROOT")
        if lfs_root and self._serve_lfs(lfs_root):
            return
        if not self._authorized():
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="git"')
            self.end_headers()
            return

        length = int(self.headers.get("Content-Length", "0") or "0")
        body = self.rfile.read(length) if length else b""

        path = self.path
        if "?" in path:
            path_info, query_string = path.split("?", 1)
        else:
            path_info, query_string = path, ""

        env = os.environ.copy()
        env.update(
            {
                "GIT_PROJECT_ROOT": os.environ["GIT_PROJECT_ROOT"],
                "GIT_HTTP_EXPORT_ALL": "1",
                "REQUEST_METHOD": self.command,
                "PATH_INFO": path_info,
                "QUERY_STRING": query_string,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "CONTENT_LENGTH": str(len(body)),
            }
        )

        result = subprocess.run(
            ["git", "http-backend"],
            input=body if body else None,
            capture_output=True,
            env=env,
        )
        if result.returncode != 0:
            self.send_response(500)
            self.end_headers()
            self.wfile.write(result.stderr or b"git http-backend failed")
            return

        raw = result.stdout
        if b"\r\n\r\n" not in raw:
            self.send_response(500)
            self.end_headers()
            self.wfile.write(b"invalid CGI response")
            return

        header_block, payload = raw.split(b"\r\n\r\n", 1)
        status = 200
        extra_headers: list[tuple[str, str]] = []
        for line in header_block.decode("latin-1").split("\r\n"):
            if not line:
                continue
            lower = line.lower()
            if lower.startswith("status:"):
                parts = line.split()
                if len(parts) >= 2:
                    status = int(parts[1])
            elif ":" in line:
                name, value = line.split(":", 1)
                extra_headers.append((name.strip(), value.strip()))

        self.send_response(status)
        for name, value in extra_headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        self._run_backend()

    def do_POST(self):
        self._run_backend()

    def do_PUT(self):
        self._run_backend()


def main() -> int:
    host = os.environ.get("GIT_HTTP_HOST", "127.0.0.1")
    # Port 0 lets the kernel pick a free port, which is then reported below:
    # there is no window in which another process can take a port chosen
    # ahead of time.
    port = int(os.environ.get("GIT_HTTP_PORT", "0") or "0")
    root = os.environ["GIT_PROJECT_ROOT"]
    os.makedirs(root, exist_ok=True)
    server = HTTPServer((host, port), GitHttpBackendHandler)
    port = server.server_address[1]
    print(f"listening on {host}:{port} root={root}", flush=True)
    server.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
