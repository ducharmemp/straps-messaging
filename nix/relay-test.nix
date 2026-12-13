{ relayModule }:
{
  name = "straps-relay";
  nodes.machine = { pkgs, ... }: {
    imports = [ relayModule ];
    services.straps-relay.enable = true;
    environment.systemPackages = [ pkgs.curl pkgs.iproute2 ];
    virtualisation.memorySize = 1536;
  };
  testScript = ''
    import hashlib
    import json
    import shlex

    route = "11" * 16
    message = "44" * 16
    tokens = [bytes([n]) * 32 for n in range(4)]
    routes = [
        dict(id=rid, pair="33" * 16, direction=direction,
             send_sha256=hashlib.sha256(tokens[2*i]).hexdigest(),
             receive_sha256=hashlib.sha256(tokens[2*i+1]).hexdigest())
        for i, (rid, direction) in enumerate([
            (route, "editor-to-app"), ("22" * 16, "app-to-editor")
        ])
    ]
    config = shlex.quote(json.dumps(dict(listen="127.0.0.1:8080", routes=routes)))
    url = f"http://127.0.0.1:8080/v1/mailboxes/{route}"
    curl = "curl -sS --max-time 3 -o /dev/null -w '%{http_code}'"
    send = f"-H 'Authorization: Bearer {tokens[0].hex()}'"
    receive = f"-H 'Authorization: Bearer {tokens[1].hex()}'"
    socket = "/run/straps-relay-kvrocks/kvrocks.sock"

    machine.start(allow_reboot=True)
    machine.wait_for_unit("multi-user.target")
    machine.succeed(f"umask 077; mkdir -p /etc/straps-relay; printf '%s' {config} >/etc/straps-relay/relay.json")
    machine.succeed("systemctl restart straps-relay.service")
    machine.wait_for_unit("straps-relay-kvrocks.service")
    machine.wait_until_succeeds("journalctl -u straps-relay.service -o cat | grep -F 'Kvrocks registration failed'")
    machine.fail(f"{curl} {receive} {url}")
    machine.succeed(f"test -S {socket}; test $(stat -c %a {socket}) = 700")
    machine.succeed(f"runuser -u nobody -- test ! -S {socket}")
    assert "kvrocks" not in machine.succeed("ss -lntp")

    machine.succeed("systemctl start straps-relay-init.service; systemctl restart straps-relay.service")
    machine.wait_until_succeeds(f'test "$({curl} {receive} {url})" = 204')
    machine.succeed(f'test "$({curl} {url})" = 401')
    for path in ("/admin/", "/admin/admin.js"):
        assert machine.succeed(f"{curl} http://127.0.0.1:8080{path}") == "404"
    for path in ("pair/start", "pair/finish", "approve/start", "approve/finish"):
        assert machine.succeed(f"{curl} -X POST http://127.0.0.1:8080/admin/{path}") == "404"
    slot = "http://127.0.0.1:8080/v1/pairing/00000000000000000000000000000051/1"
    assert machine.succeed(f"{curl} {slot}") == "404"
    assert machine.succeed(f"{curl} -X PUT -H 'Content-Type: application/octet-stream' --data-binary 0123456789abcdef0123456789abcdefm1 {slot}") == "404"
    machine.fail("systemctl start straps-relay-init.service")
    assert machine.succeed(f"{curl} {send} -H 'Content-Type: application/octet-stream' --data-binary opaque-fixture {url}/{message}") == "201"

    boot_id = machine.succeed("cat /proc/sys/kernel/random/boot_id")
    machine.reboot()
    assert machine.succeed("cat /proc/sys/kernel/random/boot_id") != boot_id
    machine.wait_until_succeeds(f'test "$({curl} {receive} {url})" = 200')
    machine.succeed(f"curl -fsS {receive} -D /tmp/headers -o /tmp/body {url}")
    machine.succeed("test $(cat /tmp/body) = opaque-fixture")
    machine.succeed(f"tr -d '\\r' </tmp/headers | grep -Fix 'message-id: {message}'")
    ack = machine.succeed("awk 'tolower($1)==\"ack-token:\" {sub(/\\r$/, \"\", $2); print $2}' /tmp/headers").strip()
    assert ack, "missing acknowledgment token"
    assert machine.succeed(f"{curl} {receive} -H 'Ack-Token: {ack}' -X DELETE {url}") == "204"
    machine.succeed(f'test "$({curl} {receive} {url})" = 204')
  '';
}
