"""The service as the generated clients of scripts/check-client.sh meet it: it takes a document only as what its
Content-Type says, and gives the next page only for the cursor of the last one as it was."""
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qsl, urlsplit

INVOICE = json.load(open("invoice.json"))
DEFAULTS = {"self_billing": False, "out_of_scope": False}  # the schema's; a client may write them out
UBL = b"<Invoice/>"
SUBMIT = json.load(open("openapi.json"))["paths"]["/v1/documents"]["post"]
DOCUMENT = SUBMIT["responses"]["202"]["content"]["application/json"]["example"]


class Stub(BaseHTTPRequestHandler):
    def answer(self, status, body, content_type="application/json"):
        body = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def refuse(self, what):
        print("refused:", what, flush=True)
        self.answer(400, {"error": "bad_request", "message": what})

    def log_message(self, *_):
        pass  # only what is refused

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        kind, key = self.headers["Content-Type"], self.headers["Authorization"]
        if kind == "application/json":
            taken = DEFAULTS | json.loads(body) == DEFAULTS | INVOICE
        else:
            taken = kind == "application/xml" and body == UBL
        if taken and key == "Bearer fasp_test_key":
            self.answer(202, DOCUMENT)
        else:
            self.refuse(f"{key}, {kind}: {body.decode()}")

    def do_GET(self):
        url = urlsplit(self.path)
        query = dict(parse_qsl(url.query))
        cursor = {"next_before": DOCUMENT["created_at"], "next_before_id": DOCUMENT["id"]}
        if url.path == f"/v1/documents/{DOCUMENT['id']}/xml":
            self.answer(200, UBL, "application/xml; charset=UTF-8")
        elif url.path == f"/v1/documents/{DOCUMENT['id']}/evidence":
            self.answer(200, b"<Envelope/>", "application/soap+xml; charset=UTF-8")
        elif url.path == "/v1/archive/export":
            self.answer(200, b'{"number": "1"}\n{"number": "2"}\n', "application/x-ndjson")
        elif url.path == "/v1/lookup":
            self.answer(200, {**query, "reachable": True, "document_type": "invoice", "sandbox": True})
        elif "before" not in query:
            self.answer(200, {"items": [DOCUMENT], **cursor})
        elif [query["before"], query["before_id"]] == list(cursor.values()):
            self.answer(200, {"items": [], "next_before": None, "next_before_id": None})
        else:
            self.refuse(self.path)


server = HTTPServer(("127.0.0.1", 8080), Stub)
print("ready", flush=True)
server.serve_forever()
