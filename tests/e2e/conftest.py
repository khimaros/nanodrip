"""the page as the simulator serves it, for tests that run its script."""

import http.client

import pytest
from cryptography.hazmat.primitives.asymmetric import ec
from harness import CODE, Run
from sensor import Sensor


@pytest.fixture(scope="session")
def page(tmp_path_factory):
    tmp_path = tmp_path_factory.mktemp("page")
    signer = ec.generate_private_key(ec.SECP256R1())
    run = Run(Sensor(CODE, signer.public_key()), tmp_path, signer, args=["--http", "127.0.0.1:0"])
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    path = tmp_path / "index.html"
    path.write_bytes(conn.getresponse().read())
    run.close()
    return path
