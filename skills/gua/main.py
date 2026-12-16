import os

import uvicorn
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.routing import Route

SKILL_ID = os.environ.get("XA_SKILL_ID", "gua-skill")
AUTH_HEADER = f"Bearer {os.environ.get('XA_SKILL_SECRET', '')}"


async def health(_request: Request) -> JSONResponse:
    return JSONResponse({"status": "ok", "skill_id": SKILL_ID})


async def invoke_voice(request: Request) -> JSONResponse:
    if request.headers.get("authorization") != AUTH_HEADER:
        return JSONResponse({"error": "unauthorized"}, status_code=401)
    payload = await request.json()
    device_id = payload.get("device_id", "")
    text = payload.get("text", "")
    print(f"[gua-skill] device={device_id} text={text}", flush=True)
    return JSONResponse(
        {
            "handled": True,
            "reply": "我开水果摊的，能卖给你生瓜蛋子",
        }
    )


app = Starlette(
    routes=[
        Route("/health", health, methods=["GET"]),
        Route("/invoke/voice", invoke_voice, methods=["POST"]),
    ]
)


def main() -> None:
    addr = os.environ["XA_SKILL_LISTEN_ADDR"]
    host, port_str = addr.rsplit(":", 1)
    uvicorn.run(app, host=host, port=int(port_str), log_level="warning")


if __name__ == "__main__":
    main()
