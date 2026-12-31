{ relayModule, clientPackage, interopPackage }:
{
  name = "straps-relay-pairing";
  nodes.machine = { pkgs, ... }: {
    imports = [ relayModule ];
    services.straps-relay = {
      enable = true;
      adminOrigin = "https://relay.test";
    };
    networking.hosts."127.0.0.1" = [ "relay.test" ];
    networking.useDHCP = false;
    services.nginx = {
      enable = true;
      appendHttpConfig = "access_log off;";
      virtualHosts."relay.test" = {
        onlySSL = true;
        sslCertificate = "/var/lib/test-tls/server.crt";
        sslCertificateKey = "/var/lib/test-tls/server.key";
        locations."/" = { proxyPass = "http://127.0.0.1:8080"; extraConfig = "proxy_set_header Host $host;"; };
      };
    };
    systemd.services.test-tls = {
      before = [ "nginx.service" ];
      requiredBy = [ "nginx.service" ];
      serviceConfig = { Type = "oneshot"; RemainAfterExit = true; StateDirectory = "test-tls"; UMask = "0077"; };
      path = [ pkgs.openssl ];
      script = ''
        cd /var/lib/test-tls
        if [ ! -e server.crt ]; then
          openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj /CN=TestCA -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign -keyout ca.key -out ca.crt
          openssl req -new -newkey rsa:2048 -nodes -subj /CN=relay.test -keyout server.key -out server.csr
          printf '%s\n' 'subjectAltName=DNS:relay.test' 'extendedKeyUsage=serverAuth' 'basicConstraints=CA:FALSE' >server.ext
          openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 7 -extfile server.ext -out server.crt
        fi
        chgrp nginx server.key
        chmod 0640 server.key
        chmod 0644 ca.crt server.crt
      '';
    };
    environment.systemPackages = [ clientPackage interopPackage pkgs.curl pkgs.jq pkgs.chromium pkgs.nssTools (pkgs.python3.withPackages (p: [ p.playwright ])) ];
    virtualisation.memorySize = 2560;
    virtualisation.cores = 2;
  };
  testScript = ''
    import json
    import re
    import shlex

    def grab(pattern, path):
        match = re.search(pattern, machine.succeed(f"cat {path}"))
        assert match is not None, f"{pattern} not found in {path}"
        return match.group(1)

    machine.start()
    machine.wait_for_unit("nginx.service")
    script = "STRAPS_PAIRING_FIXTURE=${../rust/tests/fixtures/pairing-known-answer.json} NODE_EXTRA_CA_CERTS=/var/lib/test-tls/ca.crt python3 ${../tests/browser/admin.py}"
    machine.succeed(f"{script} configure")
    machine.succeed("systemctl start straps-relay-init.service; systemctl restart straps-relay.service")
    machine.wait_for_open_port(8080)
    machine.succeed(f"{script} browser")
    probe = "curl -s -o /dev/null -w '%{http_code}' -X PUT"
    assert machine.succeed(f"{probe} http://127.0.0.1:8080/v1/pairing/00000000000000000000000000000000/1").strip() == "415"
    assert machine.succeed(f"{probe} --cacert /var/lib/test-tls/ca.crt https://relay.test/v1/pairing/00000000000000000000000000000000/1").strip() == "415"
    headers = machine.succeed("head -c 33 /dev/zero | curl -s -D - -o /dev/null -X PUT -H 'Content-Type: application/octet-stream' --data-binary @- --cacert /var/lib/test-tls/ca.crt https://relay.test/v1/pairing/$(python3 -c 'import secrets; print(secrets.token_hex(16))')/1").lower()
    assert headers.split()[1] == "201" and "slot-expires-in:" in headers, headers
    assert machine.succeed("curl -s -o /dev/null -w '%{http_code}' --cacert /var/lib/test-tls/ca.crt https://relay.test/admin/").strip() == "200"

    env = "export SSL_CERT_FILE=/var/lib/test-tls/ca.crt; cd /tmp/pair;"
    machine.succeed("mkdir -m 700 /tmp/pair && cd /tmp/pair && mkfifo sas asas")
    machine.succeed(f"{env} (straps-message-client --state editor pair https://relay.test laptop 0<>sas >editor.out 2>editor.err; echo $? >editor.exit) >/dev/null 2>&1 &")
    machine.wait_until_succeeds("grep -q 'Pairing code: ' /tmp/pair/editor.err", timeout=30)
    code = grab(r"Pairing code: ([0-9A-Z-]+)", "/tmp/pair/editor.err")
    machine.succeed(f"{env} (interop pair-respond https://relay.test {code} 0<>asas >app.out 2>app.err; echo $? >app.exit) >/dev/null 2>&1 &")
    machine.wait_until_succeeds("grep -q 'Type this number on the machine: ' /tmp/pair/app.err", timeout=60)
    sas = grab(r"Type this number on the machine: ([0-9]{6})", "/tmp/pair/app.err")
    machine.succeed(f"echo {sas} >/tmp/pair/sas")
    machine.wait_until_succeeds("grep -q 'Type this number on the phone: ' /tmp/pair/editor.err", timeout=60)
    asas = grab(r"Type this number on the phone: ([0-9]{6})", "/tmp/pair/editor.err")
    machine.succeed(f"echo {asas} >/tmp/pair/asas")
    machine.wait_until_succeeds("test -e /tmp/pair/editor.exit && test -e /tmp/pair/app.exit", timeout=60)
    machine.succeed("test $(cat /tmp/pair/editor.exit) = 0 && test $(cat /tmp/pair/app.exit) = 0")
    pair = machine.succeed("jq -r .pair /tmp/pair/editor.out").strip()
    assert machine.succeed("jq -r .label /tmp/pair/editor.out").strip() == "laptop"
    assert machine.succeed("jq -r .app.pair /tmp/pair/app.out").strip() == pair
    assert machine.succeed("jq -r .label /tmp/pair/app.out").strip() == "laptop"
    machine.succeed("cd /tmp/pair && ls -A editor | sort | tr '\\n' ' ' | grep -qx 'lock state.json '")

    def helper(role, command, value=None):
        stdin = "" if value is None else f"printf %s {shlex.quote(json.dumps(value))} | "
        return json.loads(machine.succeed(f"{env} {stdin}straps-message-client --state {role} {command}"))

    def saved(role):
        return json.loads(machine.succeed(f"cat /tmp/pair/{role}/state.json"))

    def texts(page):
        return [record["body"]["text"] for record in page]

    def note(text):
        return {"type": "note", "body": {"text": text}}

    thread = "0123456789abcdef0123456789abcdef"
    instance = "abcdef0123456789abcdef0123456789"
    asked = "11111111111111111111111111111111"

    def note_reply(text):
        return {"type": "note.reply", "body": {"text": text, "reply": asked}}

    machine.succeed(f"{env} jq -c .app app.out | straps-message-client --state app init")
    early = helper("app", "send", [note_reply("before approval")])
    assert early["status"] == "queued" and early["pending"] == 1 and "returned 401" in early["error"], early
    machine.succeed("jq -c .routes /tmp/pair/app.out >/tmp/pair/routes.json")
    machine.succeed(f"{script} approve /tmp/pair/routes.json")

    sent = helper("editor", "send", [note("from editor"), {"type": "session.message", "thread": thread, "body": {"role": "assistant", "text": "second record"}}])
    assert sent["status"] == "sent" and sent["pending"] == 0 and len(sent["ids"]) == 2, sent
    assert saved("editor")["reservations"] == 1
    page = helper("app", "receive")
    assert texts(page) == ["second record", "from editor"] and [record["id"] for record in page] == sent["ids"][::-1], page
    retried = helper("app", "retry </dev/null")
    assert retried == {"status": "sent", "pending": 0}, retried
    phone = helper("app", "send", [note_reply("from phone")])
    assert phone["status"] == "sent" and phone["pending"] == 0, phone
    page = helper("editor", "receive")
    assert texts(page) == ["from phone", "before approval"], page
    assert len(saved("editor")["batch"]) == 2
    assert helper("editor", f"reply {asked}")["body"]["text"] == "before approval"
    large = json.loads(machine.succeed(f"{env} jq -nc '[{{type:\"org.large\",body:{{text:(\"x\"*100000)}}}}]' | straps-message-client --state editor send"))
    assert large["status"] == "sent" and large["pending"] == 0, large
    assert saved("editor")["reservations"] == 4
    page = helper("app", "receive")
    assert len(page) == 3 and page[0]["id"] == large["ids"][0] and page[0]["body"]["text"] == "x" * 100000, [record["id"] for record in page]
    assert len(saved("app")["batch"]) == 3

    upstream = "ss -tnH state established '( dport = :8080 )' | grep -q ."
    machine.succeed(f"{env} (straps-message-client --state app wait >wake.out 2>wake.err; date +%s%N >wake.done) >/dev/null 2>&1 & echo $! >wake.pid")
    machine.wait_until_succeeds(upstream, timeout=5)
    machine.succeed("sleep 1; kill -0 $(cat /tmp/pair/wake.pid)")
    machine.succeed(f"{env} date +%s%N >wake.sent; echo '[{{\"type\":\"note\",\"body\":{{\"text\":\"wake\"}}}}]' | straps-message-client --state editor send")
    machine.wait_until_succeeds("test -e /tmp/pair/wake.done", timeout=15)
    assert machine.succeed("cat /tmp/pair/wake.out").strip() == '{"status":"ready"}'
    woken = int(machine.succeed("cd /tmp/pair; echo $(( $(cat wake.done) - $(cat wake.sent) ))").strip())
    assert 0 <= woken < 3_000_000_000, woken
    assert texts(helper("app", "receive"))[0] == "wake"

    status, waited = machine.succeed(f"{env} start=$(date +%s%N); straps-message-client --state app wait; echo $(( $(date +%s%N) - start ))").split()
    assert status == '{"status":"empty"}' and 7_500_000_000 <= int(waited) < 11_000_000_000, (status, waited)

    machine.succeed(f"{env} straps-message-client --state editor wait >/dev/null 2>&1 & echo $! >lock.pid")
    machine.wait_until_succeeds(upstream, timeout=5)
    machine.succeed(f"{env} echo '[{{\"type\":\"note\",\"body\":{{\"text\":\"during wait\"}}}}]' | timeout 5 straps-message-client --state editor send")
    machine.succeed("kill -0 $(cat /tmp/pair/lock.pid)")
    assert texts(helper("app", "receive"))[0] == "during wait"
    machine.wait_until_succeeds(f"! kill -0 $(cat /tmp/pair/lock.pid) && ! {upstream}", timeout=15)

    machine.succeed(f"{env} straps-message-client --state app wait >/dev/null 2>&1 & echo $! >abort.pid")
    machine.wait_until_succeeds(upstream, timeout=5)
    machine.succeed("sleep 1; kill $(cat /tmp/pair/abort.pid)")
    machine.wait_until_succeeds(f"! kill -0 $(cat /tmp/pair/abort.pid) && ! {upstream}", timeout=3)
    waiters = machine.succeed(f"{env} for i in 1 2 3 4 5 6 7 8; do straps-message-client --state app wait >waiter$i.out 2>&1 & done; wait; cat waiter?.out")
    assert waiters.split() == ['{"status":"empty"}'] * 8, waiters

    machine.succeed("sleep infinity >/dev/null 2>&1 & echo $! >/tmp/pair/sleeper.pid")
    registration = {
        "instance": instance,
        "pid": int(machine.succeed("cat /tmp/pair/sleeper.pid")),
        "cwd": "/tmp/pair",
        "sessions": [{"thread": thread, "title": "Pairing session", "status": "idle", "as_of": int(machine.succeed("date +%s%3N"))}],
        "sections": {"org.test": {"n": 1}},
    }
    first = helper("editor", "sync", registration)
    assert first["slots"] == "sent" and first["section_errors"] == [] and first["cut"] == [], first
    assert helper("editor", "sync", registration)["slots"] == "unchanged"
    slots = "curl -sf --cacert /var/lib/test-tls/ca.crt -H \"Authorization: Bearer $(jq -r .app.receive.token app.out)\" https://relay.test/v1/mailboxes/$(jq -r .app.receive.route app.out)/slots"

    def listing():
        return json.loads(machine.succeed(f"{env} {slots}"))["slots"]

    def section(n):
        machine.succeed(f"{env} {slots}/{n} -D slot.head -o slot.body")
        mid = grab(r"(?i)message-id: ([0-9a-f]{32})", "/tmp/pair/slot.head")
        return mid, json.loads(machine.succeed(f"{env} jq -nc --rawfile envelope slot.body --arg mid {mid} --slurpfile app app.out '{{key:$app[0].app.receive.key,context:{{pair:$app[0].app.pair,route:$app[0].app.receive.route,mid:$mid,direction:\"editor-to-app\"}},envelope:$envelope}}' | interop decode-section"))

    listed = listing()
    assert [slot["n"] for slot in listed] == [0, 1, 2], listed
    mid, sessions = section(0)
    assert mid == listed[0]["id"] and sessions["name"] == "sessions", sessions
    assert sessions["body"] == {"items": registration["sessions"], "cut": 0}, sessions
    mid, host = section(1)
    assert mid == listed[1]["id"] and host["name"] == "machine", host
    assert host["body"]["instances"] == [{"id": instance, "cwd": "/tmp/pair", "sessions": 1}], host
    mid, extension = section(2)
    assert mid == listed[2]["id"] and extension["name"] == "org.test", extension
    assert extension["body"] == {"instances": [{"id": instance, "body": {"n": 1}}]}, extension

    helper("app", "send", [{"type": "session.send", "thread": thread, "body": {"text": "to session"}}])
    helper("editor", "receive")
    delivered = helper("editor", "sync", registration)
    assert texts(delivered["deliver"]) == ["to session"] and delivered["undeliverable"] == [], delivered
    assert helper("editor", "sync", registration)["deliver"] == []

    reserved = saved("editor")["reservations"]
    machine.succeed("sleep 61")
    touched = helper("editor", "sync", registration)
    assert touched["slots"] == "sent", touched
    after = listing()
    assert [slot["id"] for slot in after] == [slot["id"] for slot in listed], after
    assert after[1]["age"] < 30 <= after[0]["age"], after
    assert saved("editor")["reservations"] == reserved
    assert machine.succeed("curl -s -o /dev/null -w '%{http_code}' --cacert /var/lib/test-tls/ca.crt https://relay.test/v1/mailboxes/00000000000000000000000000000000/slots").strip() == "401"
  '';
}
