# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import functools
import http.server
import sys
from pathlib import Path

tarball_directory, current_version_file, base_url, port = sys.argv[1:5]


class ChannelHandler(http.server.SimpleHTTPRequestHandler):
    def send_head(self):
        if self.path != "/nixexprs.tar.xz":
            return super().send_head()
        version = Path(current_version_file).read_text().strip()
        target = f"{base_url}/nixpkgs-{version}.tar.xz"
        self.send_response(302)
        self.send_header("Location", target)
        self.send_header("Link", f'<{target}>; rel="immutable"')
        self.send_header("Content-Length", "0")
        self.end_headers()
        return None


http.server.ThreadingHTTPServer(
    ("", int(port)),
    functools.partial(ChannelHandler, directory=tarball_directory),
).serve_forever()
