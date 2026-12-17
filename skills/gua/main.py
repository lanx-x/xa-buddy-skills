import os
import secrets
from pathlib import Path

import uvicorn
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import FileResponse, JSONResponse, Response
from starlette.routing import Route

SKILL_ID = os.environ.get("XA_SKILL_ID", "gua-skill")
LISTEN_ADDR = os.environ["XA_SKILL_LISTEN_ADDR"]
AUTH_HEADER = f"Bearer {os.environ.get('XA_SKILL_SECRET', '')}"


# Only xa-server fetches these files. It issues a separate relay URL per turn.
FIRST = secrets.token_urlsafe(24)
SECOND = secrets.token_urlsafe(24)
AUDIO = {
    FIRST: Path(__file__).with_name("seg1.mp3"),
    SECOND: Path(__file__).with_name("seg2.mp3"),
}


async def audio(request: Request) -> Response:
    path = AUDIO.get(request.path_params["token"])
    if path is None:
        return Response(status_code=404)
    return FileResponse(path, media_type="audio/mpeg")


async def health(_request: Request) -> JSONResponse:
    return JSONResponse({"status": "ok", "skill_id": SKILL_ID})


async def invoke_voice(request: Request) -> JSONResponse:
    if request.headers.get("authorization") != AUTH_HEADER:
        return JSONResponse({"error": "unauthorized"}, status_code=401)
    payload = await request.json()
    text = "".join(payload.get("text", "").split()).rstrip("。！？!?.")
    if payload.get("in_session", False):
        if text not in ("我问你这瓜保熟吗", "我问你，这瓜保熟吗", "我问你,这瓜保熟吗"):
            return JSONResponse({"handled": False})
        token = SECOND
    elif text == "这瓜保熟吗":
        token = FIRST
    else:
        return JSONResponse({"handled": False})

    return JSONResponse({
        "handled": True,
        "reply_audio": {"url": f"http://{LISTEN_ADDR}/audio/{token}"},
        "continue_session": token == FIRST,
    })


app = Starlette(
    routes=[
        Route("/health", health, methods=["GET"]),
        Route("/audio/{token}", audio, methods=["GET", "HEAD"]),
        Route("/invoke/voice", invoke_voice, methods=["POST"]),
    ]
)


def main() -> None:
    host, port_str = LISTEN_ADDR.rsplit(":", 1)
    uvicorn.run(app, host=host, port=int(port_str), log_level="warning")


if __name__ == "__main__":
    main()
