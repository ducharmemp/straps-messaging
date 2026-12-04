{ relayModule }:
{
  name = "straps-relay-admin-browser";
  nodes.machine = { pkgs, ... }: {
    imports = [ relayModule ];
    services.straps-relay = {
      enable = true;
      adminOrigin = "https://relay.test";
    };
    networking.hosts."127.0.0.1" = [ "relay.test" ];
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
    environment.systemPackages = [ pkgs.chromium pkgs.nssTools (pkgs.python3.withPackages (p: [ p.playwright ])) ];
    virtualisation.memorySize = 2560;
    virtualisation.cores = 2;
  };
  testScript = ''
    machine.start(allow_reboot=True)
    machine.wait_for_unit("nginx.service")
    machine.succeed("runuser -u nginx -- test -r /var/lib/test-tls/server.key")
    machine.fail("runuser -u nobody -- test -r /var/lib/test-tls/server.key")
    machine.fail("runuser -u nginx -- test -r /var/lib/test-tls/ca.key")
    script = "NODE_EXTRA_CA_CERTS=/var/lib/test-tls/ca.crt python3 ${../tests/browser/admin.py}"
    machine.succeed(f"{script} configure")
    machine.succeed("systemctl start straps-relay-init.service; systemctl restart straps-relay.service")
    machine.wait_for_open_port(8080)
    machine.succeed(f"{script} browser")
    machine.reboot()
    machine.wait_for_unit("nginx.service")
    machine.wait_for_open_port(8080)
    machine.succeed(f"{script} rebooted")
  '';
}
