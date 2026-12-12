"""Run only against an isolated local test instance with federation disabled.

Requires websockets 16. Creates one account and three public notes.
"""
import asyncio
import json
import secrets
import time
import urllib.request
from contextlib import AsyncExitStack

import websockets

HOST = "127.0.0.1:17303"


def post(path, body, token=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(
        f"http://{HOST}/api/v1/{path}", json.dumps(body).encode(), headers
    )
    with urllib.request.urlopen(request, timeout=90) as response:
        return json.load(response)


async def receive(socket, start):
    event = json.loads(await asyncio.wait_for(socket.recv(), 30))
    return event["body"]["id"], round((time.monotonic() - start) * 1000)


async def main():
    user = post("auth/register", {
        "handle": "usr" + secrets.token_hex(4),
        "password": secrets.token_hex(16),
    })
    token = user["accessToken"]
    url = f"ws://{HOST}/api/v1/streaming?resync=true&token={token}"
    async with AsyncExitStack() as stack:
        clients = []
        for _ in range(20):
            batch = await asyncio.gather(*(
                stack.enter_async_context(websockets.connect(url, proxy=None, open_timeout=30))
                for _ in range(50)
            ))
            clients.extend(batch)
        print("received p50_ms p95_ms max_ms")
        for _ in range(3):
            body = dict(visibility="public", text="test", isNsfw=False, fileIds=[], pollChoices=[])
            start = time.monotonic()
            note, events = await asyncio.gather(
                asyncio.to_thread(post, "notes", body, token),
                asyncio.gather(*(receive(socket, start) for socket in clients)),
            )
            if any(note_id != note["id"] for note_id, _ in events):
                raise ValueError("Unexpected event ID")
            times = sorted(ms for _, ms in events)
            print(len(times), times[499], times[949], times[-1])


if __name__ == "__main__":
    asyncio.run(main())
