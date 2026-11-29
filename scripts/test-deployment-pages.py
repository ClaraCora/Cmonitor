"""Check that post-deployment page verification uses each bundle's own route."""
import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('workstation_drill', ROOT / 'deploy/workstation/drill.py')
DRILL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(DRILL)


class Pages(BaseHTTPRequestHandler):
    public = b'public-theme-index'
    admin = b'admin-bundle-index'

    def do_GET(self):
        body = self.public if self.path == '/' else self.admin if self.path == '/clara/nodes' else b''
        self.send_response(200 if body else 404)
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class DeploymentPageTests(unittest.TestCase):
    def test_public_theme_uses_root_route(self):
        with TemporaryDirectory() as directory:
            expected = Path(directory) / 'theme.html'
            expected.write_bytes(Pages.public)
            server = ThreadingHTTPServer(('127.0.0.1', 0), Pages)
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                base = f'http://127.0.0.1:{server.server_port}'
                DRILL.verify_static_page(base, '/', expected)
                with self.assertRaises(ValueError):
                    DRILL.verify_static_page(base, '/clara/nodes', expected)
            finally:
                server.shutdown()
                server.server_close()
                thread.join()

    def test_admin_bundle_uses_admin_route(self):
        with TemporaryDirectory() as directory:
            expected = Path(directory) / 'admin.html'
            expected.write_bytes(Pages.admin)
            server = ThreadingHTTPServer(('127.0.0.1', 0), Pages)
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                base = f'http://127.0.0.1:{server.server_port}'
                DRILL.verify_static_page(base, '/clara/nodes', expected)
            finally:
                server.shutdown()
                server.server_close()
                thread.join()


if __name__ == '__main__':
    unittest.main()
