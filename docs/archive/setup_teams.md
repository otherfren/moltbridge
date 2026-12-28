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
4. Under **Client secrets** make a secret. It is shown once. Note the day it ends.
5. In the Entra admin center, **App registrations**, the app, **Authentication**: only accounts in this organization.

**The client secret** goes to one place: the prompt of `setup` on the bridge's machine (step 5). Not into the config, not
into the DAO, not into a chat with a person or an agent. Whoever has it can write to your colleagues as the bot.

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
secret_ends = "2027-12-31"
trial = true
```

- `secret_ends`: the last day of the client secret. `doctor` reminds you in the 30 days before.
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

```sh
sudo -u molt-bridge molt-bridge setup --bridge --api-key-file KEYFILE
```

It asks for the client secret; nothing shows while you type. It fetches a token for it from Microsoft, asks the DAO whether
it names this machine, and stores nothing before. Then:

```sh
sudo systemctl enable --now molt-bridge
sudo -u molt-bridge molt-bridge doctor
```

| `doctor` checks | It means |
|---|---|
| `microsoft` | Microsoft gives a token for the secret, and all three of its hosts answer |
| `secret` | failed in the last 30 days: make a new one, `new-token`, change `secret_ends`, restart |
| `public address` | called from outside, the bridge answers, and the proxy passes nothing else. Needs the bridge running |
| `guests` | always `skipped`: look yourself, step 6 |

## 6. Give the app to your colleagues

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

**[open]** The [Teams plan](../01_teams.md#8-files-secrets-privacy) records a requirement for `File.ReadSelected.User`
from 15 January 2027 and a certificate-based token from 1 March 2027. This trial uses only the download address
in the message. The package does not request that permission and the bridge cannot make that token. Check these
requirements with the administrator before a live trial.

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
| `sending  failing for ... - Microsoft refused the client secret - ...` | It ran out or was deleted. Make a new one, then `new-token`. Messages from known customers still come in |
| `sending  failing for ... - Microsoft refused the bot's token` | Look at the bot in the Developer Portal. The bridge tries again every 15 minutes |
| `sending  failing for ... - an administrator turned the bot off` | Ask your Teams administrator. Replies wait, and the bridge tries again every 15 minutes |

A reply refused with `chat not known here until the customer writes again`: after a move to another machine the bridge
learns a chat only from the customer's next message.

## The machine was broken into

What to do, in which order: [Operation](operation.md#the-machine-was-broken-into).
