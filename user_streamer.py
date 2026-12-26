import os
import re
from aiohttp import web
from pyrogram import Client

def first_env(*keys: str) -> str:
    for k in keys:
        v = os.environ.get(k, "").strip()
        if v:
            return v
    return ""


API_ID = int(first_env("JELLYFIN_API_ID", "TELEGRAM_API_ID", "TG_API_ID", "API_ID") or "0")
API_HASH = first_env("JELLYFIN_API_HASH", "TELEGRAM_API_HASH", "TG_API_HASH", "API_HASH")
SESSION_STRING = first_env("USER_SESSION_STRING", "JELLYFIN_USER_SESSION_STRING")
CHANNEL_USERNAME = os.environ.get("TELEGRAM_CHANNEL_USERNAME", "jellyfinx").lstrip("@")
CHUNK_SIZE = 1024 * 1024  # 1 MiB

app_client: Client | None = None
startup_error: str | None = None


async def on_startup(app: web.Application) -> None:
    global app_client, startup_error
    if not (API_ID and API_HASH and SESSION_STRING):
        startup_error = f"missing env: api_id={bool(API_ID)} api_hash={bool(API_HASH)} session={bool(SESSION_STRING)}"
        print(f"Pyrogram sidecar NOT started: {startup_error}", flush=True)
        return
    try:
        app_client = Client(
            "user_sidecar",
            api_id=API_ID,
            api_hash=API_HASH,
            session_string=SESSION_STRING,
            in_memory=True,
        )
        await app_client.start()
        print("Pyrogram USER_SESSION_STRING sidecar connected on 127.0.0.1:9099", flush=True)
    except Exception as exc:
        app_client = None
        startup_error = f"{type(exc).__name__}: {exc}"
        print(f"Pyrogram sidecar FAILED to start: {startup_error}", flush=True)


async def on_cleanup(app: web.Application) -> None:
    global app_client
    if app_client is not None:
        await app_client.stop()


async def stream_handler(request: web.Request) -> web.StreamResponse:
    if app_client is None:
        return web.Response(status=503, text=startup_error or "USER_SESSION_STRING not configured")

    try:
        message_id = int(request.match_info["message_id"])
    except ValueError:
        return web.Response(status=400, text="Invalid message_id")
    msg = await app_client.get_messages(CHANNEL_USERNAME, message_id)
    if not msg or not (msg.document or msg.video):
        return web.Response(status=404, text="Message or media not found")

    media = msg.video or msg.document
    total_size = media.file_size or 0
    file_name = (media.file_name or "").lower()
    content_type = "video/mp4" if file_name.endswith(".mp4") else "video/x-matroska"

    range_hdr = request.headers.get("Range")
    start = 0
    end = total_size - 1
    status = 200
    if range_hdr and total_size > 0:
        m = re.match(r"bytes=(\d*)-(\d*)", range_hdr.strip())
        if m:
            g1, g2 = m.group(1), m.group(2)
            if not g1 and g2:
                suffix = int(g2)
                start = max(0, total_size - suffix)
                end = total_size - 1
            else:
                if g1:
                    start = int(g1)
                if g2:
                    end = min(int(g2), total_size - 1)
            if start >= total_size or start > end:
                return web.Response(
                    status=416,
                    headers={"Content-Range": f"bytes */{total_size}"},
                    text="Range Not Satisfiable",
                )
            status = 206

    length = max(0, end - start + 1)
    headers = {
        "Content-Type": content_type,
        "Accept-Ranges": "bytes",
        "Content-Length": str(length),
        "Cache-Control": "no-transform",
    }
    if status == 206:
        headers["Content-Range"] = f"bytes {start}-{end}/{total_size}"

    resp = web.StreamResponse(status=status, headers=headers)
    await resp.prepare(request)

    offset_chunks = start // CHUNK_SIZE
    skip_leading = start % CHUNK_SIZE
    remaining = length

    try:
        async for chunk in app_client.stream_media(msg, offset=offset_chunks):
            if remaining <= 0:
                break
            data = chunk
            if skip_leading > 0:
                if skip_leading >= len(data):
                    skip_leading -= len(data)
                    continue
                data = data[skip_leading:]
                skip_leading = 0
            if len(data) > remaining:
                data = data[:remaining]
            await resp.write(data)
            remaining -= len(data)

        await resp.write_eof()
    except (ConnectionResetError, BrokenPipeError, OSError):
        pass
    return resp


def main() -> None:
    app = web.Application()
    app.on_startup.append(on_startup)
    app.on_cleanup.append(on_cleanup)
    app.router.add_get("/stream/{chat_id}/{message_id}", stream_handler)
    app.router.add_get("/health", lambda _: web.json_response({"ok": app_client is not None}))
    web.run_app(app, host="127.0.0.1", port=9099, access_log=None)


if __name__ == "__main__":
    main()
