# straps-messaging

Send and receive encrypted messages with the Android app through your relay. With `agent_messages` on, the agent can message or ask you; with `inbound_sessions` on, the phone can message any open top-level Straps session. straps-suite turns both on. An extension for [Straps](https://github.com/ducharmemp/straps).

The phone shows this message when the agent calls `ask_app` with a question, its context and two choices:

```text
Deploy to staging now or wait for the migration review?

Context:
Tests pass. The migration adds an index to orders.

Choices:
1. Deploy
2. Wait
```

Leave a long agent session running and answer its questions from your phone. The agent sends updates with `message_app` and waits for your reply with `ask_app`. You send and read messages yourself with `:MessengerDraft` and `:MessengerReceive`; with `watch = true`, Neovim receives each message as it arrives and tells you to open `:MessengerInbox`. The phone does not alert you to new messages; open the app and tap `↻` (Refresh inbox) to fetch them.

This README uses these terms:

- Relay: a server you run that holds encrypted messages until the other side fetches them. It stores them in Apache Kvrocks, a database that uses the Redis protocol.
- Pair: one computer running Neovim and one phone that share keys.
- Route: one of a pair's two mailboxes on the relay, one for each direction.
- Helper: `straps-message-client`, the command-line program that the extension runs. The helper and the app encrypt every message, and the relay holds no key to decrypt it.

**The helper and the Android app send every message through a relay you run, and anyone holding the paired phone can start and steer your open Straps sessions when `inbound_sessions` is on.** The relay sees message sizes, timing, and route and message IDs, and cannot read message text. The HTTPS proxy in front of the relay receives your devices' IP addresses; the relay program discards them. With `watch` on, or with `inbound_sessions` on and the machine paired, the editor sends a request about every 8 seconds while Neovim runs, so the relay and proxy learn when Neovim is open; on a relay shared with other pairs, a client that holds receive tokens for 8 routes can also tell when watch runs. With `agent_messages` on (straps-suite turns it on), the agent can send its message text and the session title, both encrypted, to your phone through the relay, and your reply to an `ask_app` question returns to the agent as a tool result, which Straps sends to the session's provider. With `inbound_sessions` on (straps-suite turns it on), once the machine is paired, the editor sends the title and thread ID of each open top-level session, up to 64, to the phone, encrypted, whenever the list changes and every 30 minutes, and a message you send to a session from the phone becomes your input to that session: it starts or steers the session, and Straps sends it to the session's provider. Anyone holding the paired phone can do the same. See `:help straps-messenger-data` for the full list.

## Requirements

- Neovim 0.11 or newer, [Straps](https://github.com/ducharmemp/straps) and the `straps-message-client` helper on the computer that runs Neovim, with `jq`, `curl` and `openssl` for the setup steps. The helper's Nix package builds only for x86_64 and aarch64 Linux; on other systems, use the `cargo install` command in [Install the helper](#install-the-helper), which nobody has tested outside Linux.
- A Linux server for the relay (NixOS for the module; otherwise Apache Kvrocks 2.17.0) with a public DNS name and HTTPS, and `curl` for one check.
- An Android phone with Android 8.0 or newer, and a computer to build the [Android app](https://github.com/ducharmemp/straps-messaging-android). You build the APK (the Android package file) yourself. The app's Nix build environment needs x86_64 Linux; [Toolchain](https://github.com/ducharmemp/straps-messaging-android#toolchain) describes a build with your own Android SDK.

The extension and the app make no paid API calls; the only cost is the server that hosts the relay.

## Install

Included in [straps-suite](https://github.com/ducharmemp/straps-suite) as `extensions.messenger`. Without the suite, add a snippet from [Standalone install](#standalone-install). Either way, set up the helper, the relay and the app with [Get started](#get-started).

## Get started

Follow these sections in order. "Machine" below means the computer that runs Neovim. The steps use `https://relay.example.org` as the relay's address.

### Install the helper

1. On the machine, run `nix profile add github:ducharmemp/straps-messaging#straps-message-client`. If Nix reports that `add` is not a recognised command, run `nix profile install` with the same arguments.
   - Without Nix, install the Rust toolchain (`cargo`), the OpenSSL development files and `pkg-config`, clone this repository and run `cargo install --locked --path rust` from its root.
   - straps-suite's Nixvim module and its `trynix` package (a flake package that starts Neovim with straps-suite configured) already put the helper on Neovim's `PATH`. Install it here anyway, because the steps below run it from a shell.
2. Set the state directory that the Neovim extension uses, and create its parent. `pair` fails with `No such file or directory` when the parent is missing. The first line asks Neovim for its state directory. That directory follows `XDG_STATE_HOME` and `NVIM_APPNAME`, as the extension's default does.

   ```sh
   state="$(nvim --clean --headless +'lua io.write(vim.fn.stdpath("state"))' +q)/straps-messenger"
   mkdir -p "$(dirname "$state")"
   ```

   If you start Neovim only through `trynix`, replace `nvim` in the first line with `nix run github:ducharmemp/straps-suite#trynix --`. Use a different path only if you also set the extension's `state` option. The directory must be new, private and outside any project. Later steps use `$state`; in a new shell, run the `state=` line again.
3. Verify: `straps-message-client` with no arguments prints a usage line that starts with `straps-message-client: usage:`.

### Provision the first pair

The relay refuses to start unless its configuration file lists at least one pair. Code pairing adds pairs later, so this first pair exists to start the relay and to test it. You do not import it on the phone.

In a new private directory, write the pair to a file. The output holds secret keys; do not print it or paste it into a transcript.

```sh
(
  umask 077
  set -o noclobber
  straps-message-client --state "$state" provision https://relay.example.org 127.0.0.1:8080 > provision.json
  jq .relay provision.json > relay.json
)
```

The parentheses run the block in a subshell, so `umask` and `noclobber` do not stay set in your shell.

If the block fails, delete `provision.json` and `relay.json` before you run it again, because `noclobber` refuses to overwrite them.

`provision` never opens or creates `$state`. `relay.json` holds only credential digests and no keys.

### Deploy the relay on NixOS

1. Deploy the relay with `relay.json` as its configuration and with `services.straps-relay.adminOrigin = "https://relay.example.org";` set, as described in [Deploy on NixOS](relay/README.md#deploy-on-nixos). `adminOrigin` turns on phone approval and the pairing slots: short-lived storage in relay memory that carries the code pairing exchange.

   On a host without NixOS, follow [Configure and run without the NixOS module](relay/README.md#configure-and-run-without-the-nixos-module) instead. Then follow [Enable phone approval without the module](relay/README.md#enable-phone-approval-without-the-module), which includes the `/run/straps-relay-admin` directory that you create at each boot.
2. Put HTTPS with a trusted certificate in front of the relay. [HTTPS proxy](relay/README.md#https-proxy) lists the requirements and gives an nginx configuration.
3. Verify the relay from the directory that holds `provision.json`, in bash. The command reads an empty mailbox of the first pair and prints `204`:

   ```sh
   curl -s -o /dev/null -w '%{http_code}\n' \
     -H @<(jq -r '"Authorization: Bearer " + .editor.receive.token' provision.json) \
     "https://relay.example.org/v1/mailboxes/$(jq -r .editor.receive.route provision.json)"
   ```

4. Run the pairing checks in [Enable phone approval on NixOS](relay/README.md#enable-phone-approval-on-nixos), steps 3 to 5. Run the probe of step 3 that targets the relay's loopback address (`127.0.0.1:8080`) on the relay host. Run the probes that target `https://relay.example.org` from the machine. Each must print the status that section names.
5. Delete `provision.json`. Keep the first pair's routes in the relay's configuration: the relay refuses to start when the configuration omits a registered route.

### Install the Android app and enroll the approver

1. Build and install the app as described in [Install on a phone](https://github.com/ducharmemp/straps-messaging-android#install-on-a-phone). No prebuilt APK exists, and the build requires you to accept the Android SDK license. The app appears as Straps Messages.
2. Create a passkey (a WebAuthn login credential held by the phone) and enroll it as the relay's approver, the one credential the relay accepts to approve new pairs: [Enroll the approver once](relay/README.md#enroll-the-approver-once). The page must show `Approver enrolled.`

### Pair with a code

The check value is a code of 12 characters in three groups of four, computed from a pair's routes; the relay's approval page asks for it before it lets you approve those routes.

**Use a code only from a machine you control. Paste the check value only right after you select Approve on relay in the Android app, which copies it to the clipboard. At any other time the clipboard may hold something else: type the value the app shows under the pair's name.** A code from someone else's machine pairs the phone with that machine, and its label can imitate one of yours.

1. On the machine, run `straps-message-client --state "$state" pair https://relay.example.org "Work laptop"`. The second argument is the label the phone shows. [The helper README](rust/README.md#messaging-commands) lists the label rules and the prompt behavior. The command prints a QR code, the relay origin and a pairing code on stderr. The code expires after 270 seconds. If `pair` reports `relay returned 404 when opening the pairing session`, the relay has pairing disabled or its proxy does not forward `/v1/pairing/`.
2. In the Android app, tap **Manage machines** (on an empty list) or `⋮`, select **Pair with machine**, then scan the QR code or type the origin and code. Check that the label and relay match the machine you started, then select **Import**.
3. The phone shows a 6-digit number. Type it at the machine's prompt without delay. A mismatch, or a session that runs out of time, aborts without writing state; select **Cancel pairing** on the phone and start again.
4. The machine saves its pairing, prints a second 6-digit number on stderr, and prints `{"status":"initialized","pair":…,"label":…}` on stdout. Type that number on the phone within 3 minutes. When the number matches, the phone confirms the pair and shows the **Paired** dialog.
5. On the phone, select **Approve on relay**. The app copies the check value to the clipboard, and the browser opens the relay's approval page with the two routes under review. Paste the check value into the page, or type the value the app shows. Compare the pair ID with the one the machine printed in step 4, then approve with your passkey. The app also shows the check value under the pair's name.
6. Verify the pair: on the machine, run `echo '{"text":"paired"}' | straps-message-client --state "$state" send`, then tap `↻` (Refresh inbox) on the phone. `send` prints `{"status":"sent","pending":0}`. Expect the message under the machine's label and no "Not approved on relay yet". If `send` fails with `relay send returned 401; saved for retry`, the relay has not approved the routes: repeat step 5, then run `straps-message-client --state "$state" retry </dev/null`.

If the phone does not show **Paired** after the machine printed its number, delete the machine's state directory and pair again. `pair` refuses to run while the directory holds a pairing. The machine deletes its new pairing and prints no number whenever it cannot confirm that the relay stored its final message.

### Send a message from Neovim

1. Install Straps and the extension: [straps-suite](https://github.com/ducharmemp/straps-suite) installs both; otherwise install [Straps](https://github.com/ducharmemp/straps) first and add a snippet from [Standalone install](#standalone-install).
2. Run `:MessengerDraft Hello from Neovim`, then `:MessengerSend` in the draft split, and select `Send`. Neovim reports `Message sent`.
3. Verify: tap `↻` (Refresh inbox) on the phone and find the message. Reply to it on the phone, then run `:MessengerReceive` in Neovim. A split shows the reply.

## Pair another machine

To pair another machine, install the helper on it ([Install the helper](#install-the-helper)) and follow [Pair with a code](#pair-with-a-code). Each phone holds up to 16 pairs. To add a pair without the pairing slots, follow [Provision a pair manually](relay/README.md#provision-a-pair-manually) in the relay README.

## Standalone install

lazy.nvim:

```lua
{
  'ducharmemp/straps-messaging',
  lazy = false,
  dependencies = { 'ducharmemp/straps' },
  main = 'straps_messenger',
  opts = {},
}
```

Keep your Straps spec with its `setup()` call; lazy.nvim runs it before this extension's setup.

vim.pack (requires Neovim 0.12):

```lua
vim.pack.add({
  'https://github.com/ducharmemp/straps',
  'https://github.com/ducharmemp/straps-messaging',
})
require('straps').setup()
require('straps_messenger').setup()
```

The flake has no Nixvim module; Nixvim users get the extension through straps-suite.

## Configuration

- `agent_messages = true` registers the agent tools `message_app` and `ask_app`. Off by default; straps-suite turns it on.
- `agent_drafts = true` registers `messenger_draft`, which opens a draft for you to review and sends nothing. Off by default; straps-suite turns it on.
- `watch = true` keeps a request waiting on the relay while Neovim runs and notifies you when messages arrive. Off by default. It needs the relay and helper from the release that added it, or a later one.
- `inbound_sessions = true` lists each open top-level Straps session on the phone, up to 64, and enters a phone message to a session as if you typed it there: it steers a running session and starts an idle one. It runs nothing until the machine is paired. Off by default; straps-suite turns it on. It needs the app, relay and helper from the release that added it, and a Straps revision with `steering.deliver`, `steering.stranded_phone` and `loop.can_start`.
- `helper` and `state` override the helper command and the state directory.

See `:help straps-messenger` for every option, command and agent tool.

## Upgrading

Update the parts in this order. An older Android app rejects version 3 messages (see [PROTOCOL.md](PROTOCOL.md#message-protocol-v3)) and leaves them queued, and an older helper rejects `thread_id`. After a helper downgrade, the older helper cannot decode the version 4 messages that the app sends to a session still on the published list: its `receive` stops at the first one and leaves it queued until the relay drops it after seven days, and every later message on that route waits behind it. To recover, upgrade the helper again, or, as the relay operator, delete the queue head.

1. **Update the Android app first.** Build and install the new APK as in [Install on a phone](https://github.com/ducharmemp/straps-messaging-android#install-on-a-phone). Build it on the same machine as before: an APK signed with another debug key installs only after you uninstall the app, which deletes its pairs.
2. Update the relay. Before you do, read [Registry upgrades and recovery](relay/README.md#registry-upgrades-and-recovery).
3. Update the helper with `nix profile upgrade straps-message-client`, or run `cargo install --locked --force --path rust` in an updated clone.
4. Update the Neovim extension in lazy.nvim or vim.pack, together with Straps.

With straps-suite through Nixvim or `trynix`, update the suite instead of steps 3 and 4; the suite updates the helper, Straps and the extension together. If you installed the helper with `nix profile` for the setup steps, also run `nix profile upgrade straps-message-client`.

The relay stores messages as encrypted bytes that it does not parse. The helper's `sync` command, which publishes the session list for the phone, needs the relay from the release that added the [latest slot](PROTOCOL.md#relay-latest-slot), the relay's overwritable store for the session list; check it with the probe in [Registry upgrades and recovery](relay/README.md#registry-upgrades-and-recovery). With an older relay, the phone receives no session list, so it sends no messages to sessions, and `:MessengerWatch` reports "Phone sessions: relay_unsupported". The extension now derives a session's `thread_id` from its transcript path, so each session that was open before the upgrade shows on the phone as a new conversation. To run an older helper again, follow the state edits in [the helper README](rust/README.md#secret-handling-and-durable-state). The extension's `watch` option needs the relay and helper from the release that added it, or a later one; with an older relay or helper, watch stops and `ask_app` receives about once a second. `straps-message-client` with no arguments prints a usage line that lists `wait` when the helper supports waiting; with straps-suite through Nixvim or `trynix`, this checks the helper on your shell's PATH, not the one the suite gives Neovim; to check that one, run `:!straps-message-client` inside Neovim. To check that the relay and its proxy support waiting, close Neovim on the paired machine so that no watch or `ask_app` receives during the check, then run this in bash there; it reads the pairing from the helper's state and sends one waiting read on the editor's receive route:

```sh
state="$(nvim --clean --headless +'lua io.write(vim.fn.stdpath("state"))' +q)/straps-messenger"
curl -s -o /dev/null -w '%{http_code} %{time_total}\n' \
  -H @<(jq -r '"Authorization: Bearer " + .pairing.receive.token' "$state/state.json") \
  "$(jq -r .pairing.origin "$state/state.json")/v1/mailboxes/$(jq -r .pairing.receive.route "$state/state.json")?wait=2"
```

If you start Neovim only through `trynix`, or set the extension's `state` option, change the `state=` line as in [Install the helper](#install-the-helper) step 2.

Expect `204` after about 2 seconds. `204` at once means the relay or proxy does not support waiting. `200` means a message is queued; run `straps-message-client --state "$state" receive` in the same shell to save it, then check again.

Verify: send two `message_app` updates from one live Straps session and one from another session with the same title. Tap `↻` (Refresh inbox) on the phone. Expect two conversations (a conversation is the set of messages that share a `thread_id`): one holds both updates from the first session, and the other holds the third update. An older helper rejects `thread_id` and an older app leaves version 3 messages queued, so two conversations on the phone show that both the app and the helper are updated.

Verify phone messages to sessions: with `inbound_sessions` on, open a Straps session and wait 10 seconds. Tap `↻` on the phone. Expect the session's conversation marked Live. Type a message in it and send it, then wait 10 seconds. Expect the message in the session as a submitted user message and a run in progress. `:MessengerWatch` reports `Phone sessions: running` when every part supports the feature.

## Documentation

`:help straps-messenger` covers commands, options, agent tools, data and privacy, and troubleshooting. [PROTOCOL.md](PROTOCOL.md) specifies the message and pairing protocols. `lua/straps_messenger/` holds the Neovim extension. `relay/` holds the relay, a message queue backed by Apache Kvrocks; [its README](relay/README.md) covers relay operation. `rust/` holds the helper; [its README](rust/README.md) covers every helper command.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md).
