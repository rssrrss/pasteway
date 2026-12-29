#!/usr/bin/env python3
"""Write an importable HTTP Shortcuts file that sends text, the clipboard, images and files to pasteway.

    python3 tools/http_shortcuts_export.py [output.json]

Reads the token and host from ~/.config/pasteway, so the file holds a secret: it is
written with mode 600 and the default path is outside the repository. Delete it
after importing it on the phone.
"""
import json
import os
import sys
import uuid
from pathlib import Path

conf = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "pasteway"
try:
    token = (conf / "token").read_text().strip()
except OSError:
    sys.exit("run `pasteway init` first")
host = (conf / "host").read_text().strip() if (conf / "host").exists() else sys.exit("no Tailscale host in " + str(conf / "host"))
out = Path(sys.argv[1]) if len(sys.argv) > 1 else Path.home() / "pasteway-http-shortcuts.json"
uid = lambda: str(uuid.uuid4())

shared_id, clip_id = uid(), uid()
url = f"https://{host}:8443/send"
auth = [{"key": "Authorization", "value": f"Bearer {token}"}]
toast = {"uiType": "toast", "successOutput": "message", "successMessage": "Sent to laptop", "failureOutput": "detailed"}


def shortcut(name, **fields):
    return {"id": uid(), "name": name, "method": "POST", "url": url, "headers": auth, "responseHandling": toast, **fields}


base = {
    "version": 90,
    "compatibilityVersion": 90,
    "title": "pasteway",
    "variables": [
        {   # filled by the Share menu: text shared from another app
            "id": shared_id, "key": "shared", "type": "text", "title": "Text to send",
            "isShareText": True, "isShareTitle": False, "rememberValue": False,
        },
        {"id": clip_id, "key": "clip", "type": "clipboard"},  # the text on the phone clipboard when it runs
    ],
    "categories": [{
        "id": uid(),
        "name": "pasteway",
        "layoutType": "medium_grid",
        "shortcuts": [
            # Share menu: text
            shortcut("pasteway text", requestBodyType="custom_text", contentType="text/plain", bodyContent="{{" + shared_id + "}}"),
            # tap its icon after copying text (WhatsApp has no Share for text)
            shortcut("pasteway clipboard", requestBodyType="custom_text", contentType="text/plain", bodyContent="{{" + clip_id + "}}"),
            # Share menu ("Send to..."): images, stickers and other files
            shortcut("pasteway file", requestBodyType="file", contentType="application/octet-stream",
                     fileUploadOptions={"fileUploadType": "file_picker"}),
        ],
    }],
}
fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
with os.fdopen(fd, "w") as f:
    json.dump(base, f, indent=2)
print(f"wrote {out} (mode 600, contains your token: delete it after importing)")
