import base64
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
CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
HIDDEN = "hidden until the check value matches"
LOADED = "Routes loaded from the approval link. Paste the check value the Straps Messages app copied, or type it from the app."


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


def check_value(records):
    text = json.dumps(records, separators=(",", ":"))
    value = int.from_bytes(hashlib.sha256(b"straps-pair-v1 routes" + text.encode()).digest()[:8], "big") >> 4
    out = "".join(CROCKFORD[value >> (55 - 5 * i) & 31] for i in range(12))
    return f"{out[:4]}-{out[4:8]}-{out[8:]}"


def shown(page):
    return [dict(zip(group.locator("dt").all_text_contents(), group.locator("dd").all_text_contents(), strict=True))
            for group in page.locator("#records dl").all()]


def confirm(page, records, typed=None):
    expect(page.locator("#approve")).to_be_visible()
    expect(page.locator("#approve")).to_be_disabled()
    assert [record["pair"] for record in shown(page)] == [HIDDEN, HIDDEN]
    page.locator("#check").fill(typed or check_value(records).lower().replace("-", " ").replace("0", "o").replace("1", "l"))
    expect(page.locator("#approve")).to_be_enabled()
    assert shown(page) == records


def review(page, n, typed=None):
    records = routes(n)
    page.locator("#routes").fill(json.dumps(records[::-1]))
    page.locator("#review").click()
    expect(page.locator("#status")).to_have_text("Paste or type the check value, then review both routes below.")
    confirm(page, records, typed)


def encode(records):
    return base64.urlsafe_b64encode(json.dumps(records, separators=(",", ":")).encode()).decode().rstrip("=")


def link(records):
    return f"#routes={encode(records)}"


def rejected_links(page):
    good = base64.urlsafe_b64encode(json.dumps(routes(56), separators=(",", ":")).encode() + b" ").decode().rstrip("=")
    alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    assert len(good) % 4 in (2, 3)
    flipped = good[:-1] + alphabet[alphabet.index(good[-1]) ^ 1]
    assert base64.urlsafe_b64decode(flipped + "=" * (-len(flipped) % 4)) == base64.urlsafe_b64decode(good + "=" * (-len(good) % 4))
    for fragment in (f"#routes={good}&extra=1", f"#routes={good}&routes={good}", "#routes=!!", f"#routes={good}&label=laptop",
                     f"#label=laptop&routes={good}", f"#Routes={good}", f"#routes={flipped}", f"#&routes={good}", f"#routes={good}&",
                     f"#routes=%{ord(good[0]):02X}{good[1:]}"):
        page.goto("about:blank")
        page.goto(ORIGIN + "/admin/" + fragment)
        expect(page.locator("#status")).to_have_text("The approval link is malformed. Select Approve on relay in the Straps Messages app again.")
        expect(page.locator("#confirmation")).to_be_hidden()
        expect(page.locator("#paste")).to_be_visible()
        assert page.locator("#routes").input_value() == ""
        assert "#" not in page.evaluate("location.href"), fragment
    page.goto("about:blank")
    page.goto(ORIGIN + "/admin/" + f"#routes={good}")
    expect(page.locator("#confirmation")).to_be_visible()


def approval_link(page, status):
    records = routes(40)
    page.goto("about:blank")
    response = page.goto(ORIGIN + "/admin/" + link(records))
    assert response.headers["cross-origin-opener-policy"] == "same-origin"
    assert "#" not in page.evaluate("location.href")
    expect(page.locator("#status")).to_have_text(LOADED)
    expect(page.locator("#paste")).to_be_hidden()
    expect(page.locator("#check")).to_be_focused()
    expect(page.locator("#check")).to_have_value("")
    expect(page.locator("#check")).to_have_attribute("placeholder", "XXXX-XXXX-XXXX")
    expect(page.locator("#confirmation")).to_be_visible()
    assert page.locator("#routes").input_value() == ""
    assert records[0]["pair"] not in page.locator("main").text_content()
    expect(page.locator("#approve")).to_be_disabled()
    text = page.locator("#confirmation").text_content()
    assert "Straps Messages app" in text and "provision" in text and "never from a message" in text
    confirm(page, records, check_value(records))
    altered = [dict(records[0]), records[1]]
    altered[0]["send_sha256"] = hashlib.sha256(b"altered").hexdigest()
    for wrong in ("0000-0000-0000", check_value(altered)):
        page.locator("#check").fill(wrong)
        expect(page.locator("#status")).to_have_text("This check value does not match these routes. Retype the value the Straps Messages app shows. If it still differs, select Cancel review and do not approve.")
        expect(page.locator("#approve")).to_be_disabled()
        assert [record["pair"] for record in shown(page)] == [HIDDEN, HIDDEN]
        assert records[0]["pair"] not in page.locator("main").text_content()
    page.evaluate(f"location.hash = {json.dumps(link(routes(48)))}")
    expect(page.locator("#status")).to_have_text(LOADED)
    expect(page.locator("#paste")).to_be_hidden()
    expect(page.locator("#check")).to_be_focused()
    expect(page.locator("#check")).to_have_value("")
    assert "#" not in page.evaluate("location.href")
    confirm(page, routes(48))
    page.locator("#cancel").click()
    expect(page.locator("#confirmation")).to_be_hidden()
    expect(page.locator("#paste")).to_be_visible()
    page.evaluate(f"location.hash = {json.dumps(link(records))}")
    confirm(page, records)
    page.locator("#approve").click()
    expect(status).to_have_text("Approved pair " + records[0]["pair"] + ".")
    expect(page.locator("#paste")).to_be_visible()
    assert request(40)[0] == 204
    conflict = [dict(record, id=f"{0xc0 + i:032x}") for i, record in enumerate(records)]
    page.goto("about:blank")
    page.goto(ORIGIN + "/admin/" + link(conflict))
    confirm(page, conflict)
    with page.expect_response("**/admin/approve/finish") as refused:
        page.locator("#approve").click()
    assert refused.value.status == 409
    expect(status).to_have_text(re.compile(r"^Approval did not complete and the review was cleared\. The relay refused these routes"))
    expect(page.locator("#confirmation")).to_be_hidden()
    expect(page.locator("#paste")).to_be_visible()
    assert request(40)[0] == 204
    rejected_links(page)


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
        vector = json.loads(Path(os.environ["STRAPS_PAIRING_FIXTURE"]).read_text())["expected"]
        assert page.evaluate("text => approvalCheck(text)", vector["routes_json"]) == vector["check"].replace("-", "")
        assert check_value(json.loads(vector["routes_json"])) == vector["check"]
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
            expect(status).to_have_text(re.compile(r"^Approval did not complete and the review was cleared\."))
            expect(page.locator("#confirmation")).to_be_hidden()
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
            assert "1" in check_value(routes(16))
            review(page, 16, check_value(routes(16)).replace("1", "I"))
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
            approval_link(page, status)
            credential, = cdp.send("WebAuthn.getCredentials", auth)["credentials"]
            with os.fdopen(os.open(CREDENTIAL, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
                json.dump(credential, f)
        assert not context.cookies() and page.evaluate("localStorage.length + sessionStorage.length") == 0
        chrome.close()


def approve(path):
    records = json.loads(Path(path).read_text())
    with sync_playwright() as p:
        chrome = p.chromium.launch(executable_path=shutil.which("chromium"))
        context = chrome.new_context(viewport={"width": 375, "height": 812}, is_mobile=True, has_touch=True)
        page = context.new_page()
        cdp = context.new_cdp_session(page)
        cdp.send("WebAuthn.enable")
        auth = cdp.send("WebAuthn.addVirtualAuthenticator", {"options": {"protocol": "ctap2", "transport": "internal", "hasResidentKey": True,
                        "hasUserVerification": True, "isUserVerified": True, "automaticPresenceSimulation": True}})
        cdp.send("WebAuthn.addCredential", {**auth, "credential": json.loads(CREDENTIAL.read_text())})
        page.goto(ORIGIN + "/admin/" + link(records))
        confirm(page, records)
        page.locator("#approve").click()
        expect(page.locator("#status")).to_have_text("Approved pair " + records[0]["pair"] + ".")
        chrome.close()


if sys.argv[1] == "configure":
    configure()
elif sys.argv[1] == "approve":
    approve(sys.argv[2])
else:
    browser(sys.argv[1] == "rebooted")
