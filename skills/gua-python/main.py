import os

import uvicorn
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.routing import Route

SKILL_ID = os.environ.get("XA_SKILL_ID", "gua-python")
LISTEN_ADDR = os.environ["XA_SKILL_LISTEN_ADDR"]
AUTH_HEADER = f"Bearer {os.environ['XA_SKILL_SECRET']}"


FIRST = "seg1.mp3"
SECOND = "seg2.mp3"


async def health(_request: Request) -> JSONResponse:
    return JSONResponse({"status": "ok", "skill_id": SKILL_ID})


async def invoke_voice(request: Request) -> JSONResponse:
    if request.headers.get("authorization") != AUTH_HEADER:
        return JSONResponse({"error": "unauthorized"}, status_code=401)
    payload = await request.json()
    text = "".join(payload.get("text", "").split()).rstrip("。！？!?.")
    # xa-server owns the session and starts the follow-up timer after playback.
    if payload.get("in_session", False):
        if text not in ("我问你这瓜保熟吗", "我问你，这瓜保熟吗", "我问你,这瓜保熟吗"):
            return JSONResponse({"handled": False})
        action = {"type": "play_audio", "source": {"type": "file", "path": SECOND}}
    elif text == "这瓜保熟吗":
        action = {
            "type": "play_audio",
            "source": {"type": "file", "path": FIRST},
            "expect_reply": {},
        }
    else:
        return JSONResponse({"handled": False})

    return JSONResponse({"handled": True, "actions": [action]})


app = Starlette(
    routes=[
        Route("/health", health, methods=["GET"]),
        Route("/invoke/voice", invoke_voice, methods=["POST"]),
    ]
)


def main() -> None:
    host, port_str = LISTEN_ADDR.rsplit(":", 1)
    uvicorn.run(app, host=host, port=int(port_str), log_level="warning")


if __name__ == "__main__":
    main()
