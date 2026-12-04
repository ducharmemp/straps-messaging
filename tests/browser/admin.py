import hashlib
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from playwright.sync_api import expect, sync_playwright


ORIGIN = "https://relay.test"
CA = "/var/lib/test-tls/ca.crt"
CREDENTIAL = Path("/root/test-approver.json")
DIRECTIONS = ["editor-to-app", "app-to-editor"]


def token(n):
    return bytes([n]) * 32


def routes(n):
    return [dict(pair=f"{n:032x}", direction=direction, id=f"{n+i+1:032x}",
                 send_sha256=hashlib.sha256(token(n+i*2)).hexdigest(),
                 receive_sha256=hashlib.sha256(token(n+i*2+1)).hexdigest()) for i, direction in enumerate(DIRECTIONS)]


def request(n, direction=0, method="GET", data=None, ack=None):
    route = routes(n)[direction]["id"]
    url = f"{ORIGIN}/v1/mailboxes/{route}"
    headers = {"Authorization": "Bearer " + token(n+direction*2+int(method != "POST")).hex()}
    if method == "POST":
        url += "/" + "a7" * 16
        headers["Content-Type"] = "application/octet-stream"
    if ack:
        headers["Ack-Token"] = ack
    req = Request(url, data=data, method=method, headers=headers)
    try:
        with urlopen(req, context=ssl.create_default_context(cafile=CA), timeout=5) as res:
            return res.status, res.read(), res.headers.get("Ack-Token")
    except HTTPError as exc:
        return exc.code, None, None


def exchange(n, direction=0):
    body = b"opaque mailbox fixture"
    assert request(n, direction, "POST", body)[0] == 201
    status, result, ack = request(n, direction)
    assert (status, result) == (200, body) and ack
    assert request(n, direction, "DELETE", ack=ack)[0] == 204


def cli(command, check=True):
    return subprocess.run(["straps-relay", command], check=check, text=True, capture_output=True)


def configure():
    os.umask(0o077)
    config = Path("/etc/straps-relay/relay.json")
    config.parent.mkdir(exist_ok=True)
    config.write_text(json.dumps(dict(listen="127.0.0.1:8080", routes=routes(8))))
    for path in (".pki/nssdb", ".local/share/pki/nssdb"):
        db = Path.home() / path
        db.mkdir(parents=True, exist_ok=True)
        subprocess.run(["certutil", "-N", "-d", "sql:" + str(db), "--empty-password"], check=True)
        subprocess.run(["certutil", "-A", "-d", "sql:" + str(db), "-n", "VM test CA", "-t", "C,,", "-i", CA], check=True)


def review(page, n):
    records = routes(n)
    page.locator("#routes").fill(json.dumps(records[::-1]))
    page.locator("#review").click()
    expect(page.locator("#approve")).to_be_visible()
    for group, record in zip(page.locator("#records dl").all(), records, strict=True):
        assert dict(zip(group.locator("dt").all_text_contents(), group.locator("dd").all_text_contents(), strict=True)) == record


def browser(rebooted):
    with sync_playwright() as p:
        chrome = p.chromium.launch(executable_path=shutil.which("chromium"))
        context = chrome.new_context(viewport={"width": 375, "height": 812}, is_mobile=True, has_touch=True)
        page = context.new_page()
        cdp = context.new_cdp_session(page)
        cdp.send("WebAuthn.enable")
        auth = cdp.send("WebAuthn.addVirtualAuthenticator", {"options": {"protocol": "ctap2", "transport": "internal", "hasResidentKey": True,
                        "hasUserVerification": True, "isUserVerified": True, "automaticPresenceSimulation": True}})
        response = page.goto(ORIGIN + "/admin/")
        assert response.status == 200 and "no-store" in response.headers["cache-control"]
        assert page.evaluate("window.isSecureContext")
        status = page.locator("#status")
        if rebooted:
            assert cli("start-pair", check=False).returncode != 0
            assert request(16)[1] == b"persist across reboot"
            exchange(8)
            assert CREDENTIAL.stat().st_mode & 0o777 == 0o600 and CREDENTIAL.stat().st_uid == 0
            cdp.send("WebAuthn.addCredential", {**auth, "credential": json.loads(CREDENTIAL.read_text())})
            CREDENTIAL.unlink()
            review(page, 24)
            page.locator("#approve").click()
            expect(status).to_have_text("Approved pair " + routes(24)[0]["pair"] + ".")
            exchange(24)
            cli("revoke-approver")
            review(page, 32)
            with page.expect_response("**/admin/approve/start") as denied:
                page.locator("#approve").click()
            assert denied.value.status == 403 and request(32)[0] == 401
            exchange(16, 1)
            assert re.fullmatch(r"[0-9]{9}\n", cli("start-pair").stdout)
        else:
            denied = subprocess.run(["runuser", "-u", "nobody", "--", "straps-relay", "start-pair"], capture_output=True)
            assert denied.returncode != 0 and not denied.stdout
            code = cli("start-pair").stdout
            assert re.fullmatch(r"[0-9]{9}\n", code)
            page.locator("#code").fill(code.strip())
            page.locator("#pair").click()
            expect(status).to_have_text("Approver enrolled.")
            expect(page.locator("#code")).to_have_value("")
            page.locator("#routes").fill(json.dumps([routes(16)[0]]))
            page.locator("#review").click()
            expect(page.locator("#approve")).to_be_hidden()
            review(page, 16)
            page.locator("#cancel").click()
            expect(page.locator("#approve")).to_be_hidden()
            review(page, 16)
            def pending_assertion(route):
                body = route.request.post_data_json
                assert json.loads(body["routes"]) == routes(16)
                response = route.fetch()
                assert response.status == 200 and response.json()["options"]["publicKey"]["userVerification"] == "required"
                exchange(8)
                assert request(16)[0] == 401
                route.fulfill(response=response)
            page.route("**/admin/approve/start", pending_assertion, times=1)
            page.locator("#approve").click()
            expect(status).to_have_text("Approved pair " + routes(16)[0]["pair"] + ".")
            exchange(8)
            exchange(16)
            exchange(16, 1)
            assert request(16, method="POST", data=b"persist across reboot")[0] == 201
            credential, = cdp.send("WebAuthn.getCredentials", auth)["credentials"]
            with os.fdopen(os.open(CREDENTIAL, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
                json.dump(credential, f)
        assert not context.cookies() and page.evaluate("localStorage.length + sessionStorage.length") == 0
        chrome.close()


if sys.argv[1] == "configure":
    configure()
else:
    browser(sys.argv[1] == "rebooted")
