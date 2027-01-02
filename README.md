# straps-messaging

Follow [Straps](https://github.com/ducharmemp/straps) sessions from your paired Android phone. With `session_sync` on, you can send messages, answer questions and approve or deny tool calls from the app.

**straps-suite turns on `session_sync` for existing pairs, so anyone with access to the paired app can read secrets in permission reviews and grant the permissions you can grant in Neovim.** To keep reviews on the computer, set `extensions.messenger.session_sync = false` before upgrading.

The app checks for messages while you keep it in the foreground and, by default, about every 15 minutes in the background. Once you enable notifications, it alerts you to new messages, questions and permission requests while the app is closed or in the background. A subagent conversation alerts only for questions and permission requests. See [Background refresh](https://github.com/ducharmemp/straps-messaging-android#background-refresh). Each loaded session buffer gets a separate conversation. For each session, sync sends its title, its run status and, for a subagent, its parent conversation's ID. Reopening a transcript starts a new conversation. Use the controls on a request to answer it. Straps accepts the first valid answer from either device. Ordinary chat cannot approve a tool call.

For messages outside a session, use `:MessengerDraft` and `:MessengerReceive`. With `watch = true`, Neovim notifies you when a message arrives in `:MessengerInbox`.

This README uses these terms:

- Relay: a server you run that holds encrypted messages until the other side fetches them. It stores them in Apache Kvrocks, a database that uses the Redis protocol.
- Pair: one computer running Neovim and one phone that share keys.
- Route: one of a pair's two mailboxes on the relay, one for each direction.
- Helper: `straps-message-client`, the command-line program that the extension runs. The helper and the app encrypt every message, and the relay holds no key to decrypt it.

The helper and app send encrypted messages through your relay. The relay sees sizes, timing, route and message IDs, and each envelope's pair ID, direction and protocol version, which is 6 for every envelope. The relay cannot see what kind of message an envelope holds. It can see which of 16 slots the editor writes and which of four sizes each holds (see [What the relay stores](relay/README.md#storage-and-limits)). Its HTTPS proxy receives both devices' IP addresses. With `watch` on or phone sessions running, requests about every 8 seconds reveal when Neovim runs, and the phone's waiting reads reveal when the app runs. A slot write every 2 seconds reveals that someone is viewing the machine in the app. On a shared relay, a client with receive tokens for 8 routes can detect those requests.

Once paired, `session_sync` sends submitted chat, assistant replies, questions and full permission reviews to the phone. Reviews can include secrets in tool inputs and standard input. With `inbound_sessions` on, the helper also sends, encrypted, up to 64 session titles and thread IDs with each session's run status and open request IDs, the machine's host name, and each running Neovim's instance ID, working directory and session count, and the machine's operating system, kernel, architecture, processor, core count, memory size and boot time. It sends them when they change, and repeats the machine description every 60 seconds so the phone can show whether the editor is running. While someone has the Machines tab of the app open, the helper also sends processor, memory, swap, load and network use every 2 seconds, with the process IDs, names, processor use and memory use of the commands that Straps sessions started. It sends no command arguments and no other processes. Phone messages can start or steer a session. Straps sends your chat and answers to agent questions to the session's provider. See `:help straps-messenger-data`.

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
2. In the Android app, tap **Open settings** (on an empty list) or `⋮`, select **Pair with machine**, then scan the QR code or type the origin and code. Check that the label and relay match the machine you started, then select **Import**.
3. The phone shows a 6-digit number. Type it at the machine's prompt without delay. A mismatch, or a session that runs out of time, aborts without writing state; select **Cancel pairing** on the phone and start again.
4. The machine saves its pairing, prints a second 6-digit number on stderr, and prints `{"status":"initialized","pair":…,"label":…}` on stdout. Type that number on the phone within 3 minutes. When the number matches, the phone confirms the pair and shows the **Paired** dialog.
5. On the phone, select **Approve on relay**. The app copies the check value to the clipboard, and the browser opens the relay's approval page with the two routes under review. Paste the check value into the page, or type the value the app shows. Compare the pair ID with the one the machine printed in step 4, then approve with your passkey. The app also shows the check value under the pair's name.
6. Verify the pair: on the machine, run `echo '[{"type":"note","body":{"text":"paired"}}]' | straps-message-client --state "$state" send`, then tap `↻` (Refresh inbox) on the phone. `send` prints a line that starts with `{"status":"sent"`. Expect the message under the machine's label and no "Not approved on relay yet". If `send` prints `"status":"queued"` with an error that names `401`, the relay has not approved the routes: repeat step 5, then run `straps-message-client --state "$state" retry </dev/null`.

If the phone does not show **Paired** after the machine printed its number, delete the machine's state directory and pair again. `pair` refuses to run while the directory holds a pairing. The machine deletes its new pairing and prints no number whenever it cannot confirm that the relay stored its final message.

### Send a message from Neovim

1. Install Straps and the extension: [straps-suite](https://github.com/ducharmemp/straps-suite) installs both; otherwise install [Straps](https://github.com/ducharmemp/straps) first and add a snippet from [Standalone install](#standalone-install).
2. Run `:MessengerDraft Hello from Neovim`, then `:MessengerSend` in the draft split, and select `Send`. Neovim reports `straps-messenger: Message sent`.
3. Verify: tap `↻` (Refresh inbox) on the phone and find the message. Reply to it on the phone, then run `:MessengerReceive` in Neovim. A split shows the reply.

### Answer a session question

1. With straps-suite, keep the default `session_sync = true`. For a standalone install, pass `{ session_sync = true }` to `require('straps_messenger').setup()`.
2. Ask a Straps session to use `ask_user` to offer two choices. Open the app and select a choice on the question.
3. Check that Neovim closes the prompt and the agent receives your answer.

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

- `session_sync = true` turns on `inbound_sessions` and shares session messages and requests with the paired app. Off by default in a standalone install. straps-suite turns it on.
- `watch = true` keeps a request waiting on the relay while Neovim runs and notifies you when messages arrive. Off by default. It needs the relay and helper from the release that added it, or a later one.
- `inbound_sessions = true` without `session_sync` lets the phone start or steer open top-level sessions without sending their chat or reviews to the phone. It runs nothing until you pair the machine. To disable phone input, set both options to false.
- `helper` and `state` override the helper command and the state directory.

See `:help straps-messenger` for every option and command.

## Upgrading

**Protocol version 6 replaces versions 1 to 5. Update the relay, the helper, Straps, the extension and the phone apps together; no part works with an older counterpart.** Close every Neovim that shares the pairing before you start. Keep the existing pair: the upgrade keeps keys, routes and reservation counts on every device.
The upgrade drops data that the new parts cannot read. Each phone app discards its stored message history and any message that was waiting to send. The helper discards messages that were waiting to send, and keeps its inbox. Empty both queues first where you can: with the old versions still installed, open the app until its inbox is current and run `:MessengerReceive` in Neovim. A version 1 to 5 envelope that is still queued when the new parts start is acknowledged, dropped and counted; the extension reports the count.

1. Update the relay. Before you do, read [Registry upgrades and recovery](relay/README.md#registry-upgrades-and-recovery). The new relay removes the `/latest` route and adds batch reads and slots, so the old helper and apps stop publishing and reading the session list until you update them.
2. Update the helper with `nix profile upgrade straps-message-client`, or run `cargo install --locked --force --path rust` in an updated clone. The helper converts its state file on first use; an older helper cannot read the converted file.
3. Update the Neovim extension in lazy.nvim or vim.pack, together with Straps.
4. Update the phone apps. For Android, build and install the new APK as in [Install on a phone](https://github.com/ducharmemp/straps-messaging-android#install-on-a-phone). Build it on the same machine as before: an APK signed with another debug key installs only after you uninstall the app, which deletes its pairs.

With straps-suite through Nixvim or `trynix`, update the suite instead of steps 2 and 3; the suite updates the helper, Straps and the extension together. If you installed the helper with `nix profile` for the setup steps, also run `nix profile upgrade straps-message-client`.

The Machines tab of the phone apps needs the helper, the extension and Straps from the release that added it, or a later one. Restart every Neovim on the machine after the update. Use one helper version per state directory: an older helper that shares the directory saves a request for live data as a record in the inbox and sends no live data. The relay needs no update if it supports [slots](PROTOCOL.md#relay-slots).

The relay stores messages as encrypted bytes that it does not parse. The helper's `sync` command, which publishes the session list for the phone, needs a relay with [slots](PROTOCOL.md#relay-slots); check it with the probe in [Registry upgrades and recovery](relay/README.md#registry-upgrades-and-recovery). With an older relay, the phone receives no session list and `:MessengerWatch` reports "Phone sessions: relay_unsupported". The extension's `watch` option needs the relay and helper from the release that added it, or a later one. If waiting fails because the relay or helper lacks support, watch stops unless `inbound_sessions` can check for messages every 60 seconds. `straps-message-client` with no arguments prints a usage line that lists `wait` when the helper supports waiting; with straps-suite through Nixvim or `trynix`, this checks the helper on your shell's PATH, not the one the suite gives Neovim; to check that one, run `:!straps-message-client` inside Neovim. To check that the relay and its proxy support waiting, close Neovim on the paired machine so that watch cannot receive messages during the check, then run this in bash there; it reads the pairing from the helper's state and sends one waiting read on the editor's receive route:

```sh
state="$(nvim --clean --headless +'lua io.write(vim.fn.stdpath("state"))' +q)/straps-messenger"
curl -s -o /dev/null -w '%{http_code} %{time_total}\n' \
  -H @<(jq -r '"Authorization: Bearer " + .pairing.receive.token' "$state/state.json") \
  "$(jq -r .pairing.origin "$state/state.json")/v1/mailboxes/$(jq -r .pairing.receive.route "$state/state.json")?wait=2"
```

If you start Neovim only through `trynix`, or set the extension's `state` option, change the `state=` line as in [Install the helper](#install-the-helper) step 2.

Expect `204` after about 2 seconds. `204` at once means the relay or proxy does not support waiting. `200` means a message is queued; run `straps-message-client --state "$state" receive` in the same shell to save it, then check again.

Verify session sync: submit a message in each of two Straps sessions with the same title. Expect two conversations on the phone, each with its own message and assistant reply. [Answer a session question](#answer-a-session-question) to check replies.

Verify phone messages to sessions: with `inbound_sessions` on, open a Straps session and wait 10 seconds. Tap `↻` on the phone. Expect the session's conversation marked Live. Type a message in it and send it, then wait 10 seconds. Expect the message in the session as a submitted user message and a run in progress. `:MessengerWatch` reports `Phone sessions: running` when every part supports the feature.

## Documentation

`:help straps-messenger` covers commands, options, data and privacy, and troubleshooting. [PROTOCOL.md](PROTOCOL.md) specifies the message and pairing protocols. `lua/straps_messenger/` holds the Neovim extension. `relay/` holds the relay, a message queue backed by Apache Kvrocks; [its README](relay/README.md) covers relay operation. `rust/` holds the helper; [its README](rust/README.md) covers every helper command.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).
