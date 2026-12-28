# Setting up a Teams bot for your DAO

**A trial.** This was never tried with Microsoft. It runs only with `trial = true` in the config, and says so at every
start, in `status` and in `doctor`. What a trial has to find out: the [run sheet](../01_teams.md#t0b-the-run-sheet).

Colleagues in your own Microsoft organization write to a bot in Teams. Each message becomes a request in your MoltRepublic
DAO; only an answer that passed the vote goes back. This guide holds what differs from the
[Telegram guide](setup_telegram.md): read its [Before you begin](setup_telegram.md#before-you-begin) first.

## What Teams cannot do here

- Only accounts of your own organization. Guests and other companies stay out.
- Colleagues can send one file with a new message. Replies are text only. A file from the DAO is refused with `files not supported`.
- Private chats only.
- **Microsoft calls the bridge.** So you need a public address, and a message written while the bridge is off may be lost.
- Microsoft and your Teams administrators can read all messages: [Customers' data](privacy.md#teams).

## Before you begin

- A Teams account that may create apps, best one made for the DAO: only the account that made the bot can manage it.
- A Teams administrator for steps 1 and 6.
- A host name like `bot.example.org` that leads to a server of your own with ports 80 and 443 open.

## 1. Create the bot at Microsoft

1. In Teams open the **Developer Portal**, **Apps**, **New app**. Under **App features** add a **Bot** and make a new one.
2. Note the bot's id: the **app id**. Note your organization's **tenant id**, in the Entra admin center under **Overview**.
3. As the bot's **endpoint address** enter `https://bot.example.org/api/messages`.
4. In the Entra admin center open **App registrations**, select the bot's app and allow only accounts in this organization.
5. **Recommended for the trial.** Have the administrator create a dedicated RSA signing key of at least 2048 bits and
   an X.509 certificate for it. Under **Certificates & secrets**, **Certificates**, upload only the public certificate.
   Keep the private key separate from the proxy's TLS key. Check that the bridge's clock is correct.

For chat alone you can still create a client secret under **Client secrets**. Record its expiry and give the secret
only to the prompt in step 5. Whoever has the private key or the secret can act as the bot. Keep both out of
the config, the DAO and chats.

## 2. The proxy

The bridge listens on its own machine only. A web server with your certificate passes on Microsoft's calls, and nothing
else: take [`teams.Caddyfile`](../../scripts/teams.Caddyfile) or [`teams.nginx.conf`](../../scripts/teams.nginx.conf) and
change the host name. Put the socket of step 3 where the comment
says. The one for nginx was never run. The proxy sees every message, so it must be yours.

If the proxy runs on another machine, join the two with WireGuard or an SSH tunnel.

## 3. Install and configure

Prepare the DAO and install as in the Telegram guide, [step 2](setup_telegram.md#2-prepare-the-dao) and
[step 3](setup_telegram.md#3-install). Then add to `/etc/molt-bridge/config.toml`:

```toml
[teams]
tenant = "11111111-2222-4333-8444-555555555555"
app = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
listen = "/run/molt-bridge/teams.sock"
public = "https://bot.example.org/api/messages"
certificate = true
trial = true
```

- Choose one method. To keep using a secret, replace `certificate = true` with `secret_ends = "2027-12-31"`
  using its actual last day. The bridge reads a certificate's expiry itself.
- `listen`: a socket that only the bridge and the proxy can open. Run `systemctl edit molt-bridge`, add the lines below, and
  put the proxy's user into the group `molt-bridge`: `sudo usermod -aG molt-bridge caddy`. Then restart the proxy.

  ```ini
  [Service]
  RuntimeDirectory=molt-bridge
  RuntimeDirectoryMode=0750
  ```

  If the proxy cannot use a socket, for example on another machine: `listen = "127.0.0.1:3978"`. Then any program on the
  bridge's machine could take the port while the bridge is off, and read messages.
- With Tor on, the bridge refuses file downloads. It cannot check the address chosen by the Tor exit and never
  switches to a direct connection. Other outgoing calls use Tor. Your public name is known either way.

## 4. Name this machine for the bot

As in the Telegram guide, [step 4](setup_telegram.md#4-name-this-machine-for-the-bot), with another bot:

```json
{"provider": "teams", "account": "<tenant id>/<app id>", "name": "<a name for the members>",
 "machine": {"key": "<the key's id from consulate_keys, not its secret>", "pk": "<the machine key>"}}
```

## 5. Set up and start

Prepare two regular files, each a single PEM block up to 32 KiB. CERTFILE holds the registered certificate.
KEYPEM holds the matching unencrypted RSA private key (PKCS#8 or PKCS#1), owned by the bridge user, mode 0600.
KEYFILE is the DAO API key.

```sh
sudo -u molt-bridge molt-bridge setup --bridge --api-key-file KEYFILE \
  --certificate-file CERTFILE --private-key-file KEYPEM
sudo systemctl enable --now molt-bridge
sudo -u molt-bridge molt-bridge doctor
```

For a client secret omit both PEM options. The prompt hides your input. Setup asks Microsoft for a chat token and
checks the DAO's machine assignment before sealing the credentials. Remove the temporary input files after setup.
The bridge can restart without them.

| `doctor` checks | It means |
|---|---|
| `microsoft` | Microsoft issues a chat token and all three hosts answer |
| `certificate` | Expiry in UTC, also in `doctor --offline` and the `trial` line of `status`. Renew if fewer than 30 days remain |
| `secret` | In the last 30 days make a new one, use `new-token`, update `secret_ends` and restart |
| `public address` | Called from outside, the bridge answers and the proxy passes nothing else. Needs the bridge running |
| `guests` | Always `skipped`. Check the app's audience in step 6 |

### Switch methods or renew a certificate

Register the new certificate first. Stop the bridge and set `certificate = true` in place of `secret_ends` if
switching from a secret. The stop keeps the key out of the command socket. Messages can be lost during the stop.

```sh
sudo systemctl stop molt-bridge
sudo -u molt-bridge molt-bridge new-token --certificate-file CERTFILE --private-key-file KEYPEM
sudo systemctl start molt-bridge
sudo -u molt-bridge molt-bridge doctor
```

To switch back, stop the bridge, replace `certificate = true` with `secret_ends` and the actual last day,
then run `new-token` without the PEM options. Enter the secret at the prompt. Restart and run `doctor`.
After a successful check, remove the old credential in Entra and secure or remove the input files.

The bridge saves the method and credential together. If a switch is interrupted, restart with the stored
credential. `status` and `doctor` show which method is active and which the config requests. Stop the bridge
and finish with `new-token` or restore the previous config, then restart. Check with `doctor`.

Older versions cannot read the new method tags. Keep a matching backup before upgrading.
Never open a certificate store or its backup with a secret-only version and an old config.
That version could send the stored key as a client secret.

## 6. Give the app to your colleagues

For files, **from 15 January 2027** append `--file-permission` to the command below. Rebuild under a new
file name, upload the replacement and have the administrator approve the resource-specific Application
permission `File.ReadSelected.User`. **Before that day** omit the switch because Teams rejects packages
that request this permission early. The command never checks the clock.

```sh
molt-bridge teams-package app.zip --name "Parcels" --developer "Example" --website https://example.org \
  --privacy https://example.org/privacy --terms https://example.org/terms
```

The administrator uploads the zip in the Teams admin center, **Teams apps**, **Manage apps**, and makes it available to
**"Specific users or groups"**, never to "Everyone". Accounts your company made itself and marked as guest look like
colleagues to the bridge. Only this setting keeps them out.

### Files from colleagues

With `trial = true` the package sets `supportsFiles` for personal chats. Replace any text-only package.
For a file trial, the administrator must allow the app to receive files and the bridge to make direct HTTPS
connections on port 443 to a single label under `sharepoint.com`. This needs DNS, public IPv4 and `tor = "off"`
with the [direct service settings](setup_telegram.md#3-install). Check [privacy](privacy.md#teams) first.
`doctor` does not test SharePoint.

**From 1 March 2027** Microsoft requires a bearer token for downloads. A token obtained with a client
secret gets HTTP 401. Use a certificate and the permission above before the change. With a certificate,
the bridge requires the attachment's `content.tenantId` to match the bot's organization. It requests a token
for the exact host in the download address, even for an address with `tempauth`. A failed login never
falls back to the link alone. Older queued addresses without a checked tenant need a fresh message.

Until then, a bot with a secret can use a link containing a nonempty `tempauth` parameter without a token.
For other links the log says `refused - certificate missing` and the DAO receives `document` with `refused`.
Microsoft gives no link lifetime or file size limit on the [page cited in the plan](../01_teams.md#13-sources).

Send one document per message, with an optional caption. The smaller of 5 MB and the DAO's voted limit applies
(64 KiB by default, see `status`). The caption and file together must also fit the customer's limit. Edits bring
no files. The DAO sees `photo` for a pasted picture and `card` for a card. If the file cannot be brought, the DAO
gets the caption and `document` with `too_large`, `refused` or `gone`. An expired link is lost. Ask the colleague to
send the file again in a new message. The bridge sends no automatic answer.

## 7. Invite a colleague and try it

1. `consulate_invite_create` with the bot, then the vote. `consulate_invite_reveal` shows the code once.
2. Make the link: `https://teams.microsoft.com/l/chat/0/0?users=28:<app id>&message=<code>`. It opens the chat with the code
   in the text box; the colleague presses **Send**. Pasting the code alone does the same.
   Somebody who was refused can try again after five minutes.
3. The bot says nothing. Tell the colleague that they can write a moment later.

## What `status` shows

| It shows | Do |
|---|---|
| `refused  calls: token 12, tenant 0, guest 1` | Calls since the start that were not taken. `token`: not from Microsoft, so anybody on the internet, and `doctor` too. `tenant`: another organization or a group. `guest`: a guest sent a good code, which stays good, or a message named a chat that is not the customer's own |
| `microsoft  failing for ... - no key list, so no message is taken` | Microsoft's list of keys cannot be fetched. The bridge tries again |
| `trial  ... certificate ended ...` | Renew as in step 5. Even after restart, messages from known customers still come in. The bridge cannot request new tokens until renewal. Both `setup` and `new-token` refuse expired certificates |
| `sending  failing for ... - Microsoft login failed` | Check the certificate registration, expiry and clock. Renew as in step 5 |
| `sending  failing for ... - Microsoft refused the client secret - ...` | It ran out or was deleted. Make a new one, then `new-token`. Messages from known customers still come in |
| `sending  failing for ... - Microsoft refused the bot's token` | Look at the bot in the Developer Portal. The bridge tries again every 15 minutes |
| `sending  failing for ... - an administrator turned the bot off` | Ask your Teams administrator. Replies wait, and the bridge tries again every 15 minutes |

A reply refused with `chat not known here until the customer writes again`: after a move to another machine the bridge
learns a chat only from the customer's next message.

## The machine was broken into

What to do, in which order: [Operation](operation.md#the-machine-was-broken-into).
