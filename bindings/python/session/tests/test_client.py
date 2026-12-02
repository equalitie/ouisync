import asyncio
import json
import secrets
import struct
import sys
import tempfile
from pathlib import Path

import pytest

from ouisync.service import Service
from ouisync.session import (
    API_PROTOCOL_VERSION,
    OuisyncError_InvalidInput,
    OuisyncError_Unsupported,
    Request_SessionGetStoreDirs,
    Response_Paths,
)
from ouisync.session.client import Client


# Directory for unix domain sockets. Not inside `tmp_path` because that one is quite long on macOS and
# the socket path wouldn't fit into the `sun_path` limit (104 bytes including the terminating NUL).
@pytest.fixture
def socket_dir():
    with tempfile.TemporaryDirectory(prefix="ouisync-", dir="/tmp") as path:
        yield Path(path)


# Run sanity check with the default API protocol transport (unix domain socket on platforms that
# support it, TCP on loopback otherwise)
async def test_sanity_check_default(tmp_path):
    await _sanity_check(tmp_path / "config")


# Run sanity check with TCP on loopback as the API protocol transport.
async def test_sanity_check_tcp(tmp_path):
    config_dir = tmp_path / "config"
    config_dir.mkdir()

    addr = f"tcp://127.0.0.1:0?auth_key={secrets.token_hex(32)}"
    (config_dir / "local_endpoint.conf").write_text(json.dumps(addr))

    await _sanity_check(config_dir)


# Run sanity check with unix domain socket at custom location as the API protocol transport.
@pytest.mark.skipif(sys.platform == "win32", reason="unix domain sockets not supported")
async def test_sanity_check_unix_custom_path(tmp_path, socket_dir):
    config_dir = tmp_path / "config"
    config_dir.mkdir()

    addr = f"unix://{socket_dir / 'ouisync.sock'}"
    (config_dir / "local_endpoint.conf").write_text(json.dumps(addr))

    await _sanity_check(config_dir)
    assert not (config_dir / "local_endpoint.sock").exists()


# Run sanity check with TCP on loopback passed explicitly to `Service.start`.
async def test_sanity_check_tcp_explicit(tmp_path):
    await _sanity_check(
        tmp_path / "config",
        local_endpoint=f"tcp://127.0.0.1:0?auth_key={secrets.token_hex(32)}",
    )


# Run sanity check with unix domain socket at custom location passed explicitly to `Service.start`.
@pytest.mark.skipif(sys.platform == "win32", reason="unix domain sockets not supported")
async def test_sanity_check_unix_explicit(tmp_path, socket_dir):
    config_dir = tmp_path / "config"

    await _sanity_check(config_dir, local_endpoint=f"unix://{socket_dir / 'ouisync.sock'}")
    assert not (config_dir / "local_endpoint.sock").exists()


# A leftover socket file in the config dir doesn't shadow the endpoint in `local_endpoint.conf`.
async def test_stale_unix_socket_ignored(tmp_path):
    config_dir = tmp_path / "config"
    config_dir.mkdir()
    (config_dir / "local_endpoint.sock").touch()

    await _sanity_check(
        config_dir,
        local_endpoint=f"tcp://127.0.0.1:0?auth_key={secrets.token_hex(32)}",
    )


# Explicitly passed endpoint takes precedence over the one in `local_endpoint.conf`.
async def test_explicit_endpoint_overrides_config(tmp_path):
    config_dir = tmp_path / "config"
    config_dir.mkdir()

    # Endpoint in the config file is invalid so the service would fail to start if it used it.
    (config_dir / "local_endpoint.conf").write_text(json.dumps("bogus://"))

    await _sanity_check(
        config_dir,
        local_endpoint=f"tcp://127.0.0.1:0?auth_key={secrets.token_hex(32)}",
    )


# Starting the service with malformed endpoint must fail.
@pytest.mark.parametrize(
    "endpoint",
    ["", "127.0.0.1:0", "bogus://", "tcp://127.0.0.1:0", "tcp://127.0.0.1:0?auth_key=xyz"],
)
async def test_start_invalid_endpoint(tmp_path, endpoint):
    with pytest.raises(OuisyncError_InvalidInput):
        await Service.start(str(tmp_path / "config"), local_endpoint=endpoint)


# Connecting to TCP service address with missing or zero port must fail.
@pytest.mark.parametrize("endpoint", ["127.0.0.1", "127.0.0.1:0", "[::1]", "[::1]:0"])
async def test_connect_tcp_invalid_port(tmp_path, endpoint):
    config_dir = tmp_path / "config"
    config_dir.mkdir()

    addr = f"tcp://{endpoint}?auth_key={secrets.token_hex(32)}"
    (config_dir / "local_endpoint.conf").write_text(json.dumps(addr))

    with pytest.raises(ValueError, match="port"):
        await Client.connect(config_dir)


# Connecting to a service that uses a different API protocol version must fail.
async def test_connect_unsupported_protocol_version(tmp_path):
    config_dir = tmp_path / "config"
    config_dir.mkdir()

    client_versions = []

    # Fake service which responds with an unsupported protocol version.
    async def handle(reader, writer):
        (client_version,) = struct.unpack(">Q", await reader.readexactly(8))
        client_versions.append(client_version)

        writer.write(struct.pack(">Q", API_PROTOCOL_VERSION + 1))
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]

    addr = f"tcp://127.0.0.1:{port}?auth_key={secrets.token_hex(32)}"
    (config_dir / "local_endpoint.conf").write_text(json.dumps(addr))

    async with server:
        with pytest.raises(OuisyncError_Unsupported):
            await asyncio.wait_for(Client.connect(config_dir), timeout=10)

    assert client_versions == [API_PROTOCOL_VERSION]


async def _sanity_check(config_dir, local_endpoint=None):
    service = await Service.start(str(config_dir), local_endpoint=local_endpoint)
    try:
        client = await Client.connect(config_dir)
        try:
            response = await client.invoke(Request_SessionGetStoreDirs())
            assert isinstance(response, Response_Paths)
        finally:
            await client.close()
    finally:
        await service.stop()
