"""Python 3.9+ example. Reads by default. Pass --add to create one task."""
import argparse
import http.client
import json
import os
import uuid


def request(port, method, path, payload=None):
    token = os.environ.get("LITELIST_HTTP_TOKEN")
    if not token:
        raise SystemExit("请先设置 LITELIST_HTTP_TOKEN")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    headers = {"Authorization": f"Bearer {token}"}
    try:
        data = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        conn.request(method, "/api/v1/" + path, data, headers)
        response = conn.getresponse()
        reply = json.loads(response.read())
        if response.status != 200 or not reply.get("success"):
            raise SystemExit(f"HTTP {response.status} {reply.get('error')}")
        return reply
    finally:
        conn.close()


def main():
    parser = argparse.ArgumentParser(description="LiteList 本地 REST 示例")
    parser.add_argument("--port", type=int, default=17381)
    parser.add_argument("--add", metavar="TEXT")
    parser.add_argument("--request-id", help="重试时沿用原请求 ID 和原文")
    args = parser.parse_args()
    if args.add is not None:
        key = args.request_id or uuid.uuid4().hex
        print("request_id", key, flush=True)
        print(request(args.port, "POST", "tasks", {"text": args.add, "request_id": key}))
    elif args.request_id:
        parser.error("--request-id 仅对 --add 有效")
    page = request(args.port, "GET", "tasks?status=pending&limit=10")["data"]
    for item in page["tasks"]:
        print(item["id"], item["text"])


if __name__ == "__main__":
    main()
