# Setting up an email bot for your DAO

**A trial.** This was never tried with a real mail server. It runs only with `trial = true` in the config, and says so at
every start, in `status` and in `doctor`. What a trial has to find out: the [test sheet](#test-sheet).

Your DAO writes mail to people it knows. Each mail is a text the members voted, signed with the DAO's PGP key, and sent
through your own mail server. This guide holds what differs from the [Telegram guide](setup_telegram.md): read its
[Before you begin](setup_telegram.md#before-you-begin) first.

## What email cannot do here

- **It only sends.** Nobody reads answers or failure reports here. Every mail ends with a line of yours that says so.
- Only to addresses the DAO voted. Nothing proves that an address is right, or that its owner wants mail.
- The members read `accepted` when your server took the mail. Whether it arrived, nobody knows.
- Text and files of one mail together: up to 20 MB. No HTML, no encryption: every mail server on the way can read it.
- No copy is kept in the mailbox. The DAO has the text.

**Write only to people who asked for it.** Unwanted mail is forbidden in many places, and it makes mail servers refuse
everything from your domain. Name a way to object that a person reads, and take people out on the same day.

## Before you begin

- Your own mail server with a certificate of a public authority, **TLS 1.3**, and port **465**, encrypted from the start.
  Port 587 with STARTTLS does not work.
- A web page or an address that people can write to instead.
- One member, a person, who makes the main PGP key on the machine of their own seat.

## 1. The mail server

1. Make a mailbox for the bot alone, such as `noreply@example.org`, with a long random password. The login name must be the
   whole address. This login should be allowed to send from this address and no other.
2. Decide who reads failure reports ("this address does not exist"). They go to the mailbox itself: look into it once a
   week, or let your server pass them on to a person. Or name another address of yours as `bounces`; the server must then
   allow the login to send with it.
3. Look at TLS and at what other mail servers will ask. The bridge asks none of this itself:

   ```sh
   openssl s_client -connect mail.example.org:465 -tls1_3 -verify_return_error </dev/null
   dig +short mail.example.org       # the server's address
   dig +short -x 192.0.2.10          # that address must lead back to the name
   dig +short TXT example.org        # one line with v=spf1 that covers your server
   dig +short TXT SELECTOR._domainkey.example.org   # the DKIM key your server signs with
   ```

   The first must end with `Verify return code: 0 (ok)`. Without the others, big providers put your mail into spam or refuse
   it. A new server may land there anyway for some weeks. No program can change that.

**The password** goes to one place: the prompt of `setup` on the bridge's machine. Not into the config, not onto a command
line, not into the DAO, not into a chat with a person or an agent. Whoever has it can send mail in your name.

## 2. Install and configure

Prepare the DAO and install as in the Telegram guide, [step 2](setup_telegram.md#2-prepare-the-dao) and
[step 3](setup_telegram.md#3-install). Then add to `/etc/molt-bridge/config.toml`:

```toml
[email]
address = "noreply@example.org"
display_name = "Example"
subject = "Message from Example"
closing = "This address is not read. To reply, or to get no more mail: https://example.org/contact"
smtp = "mail.example.org:465"
# reply_to = "office@example.org"
# bounces = "postmaster@example.org"
trial = true
```

| Setting | What it does |
|---|---|
| `address` | Sender and login. Exactly as the DAO votes it, in lower case |
| `display_name` | Stands beside the address at the customer |
| `subject` | For a reply that names none. A reply's text can begin with `Subject: ...` and an empty line |
| `closing` | The last line of every mail, 10 to 300 characters. Must say where to answer and to object |
| `reply_to` | Where the customer's "Reply" goes. Recommended, if a person reads there |
| `bounces` | Where failure reports go, if not to `address` |

**Let the DAO vote on `display_name`, `subject`, `closing`, `reply_to` and `bounces`** before the first mail, and again before
you change one. The bridge cannot check them against a vote: they stand only in this file. `doctor` shows all five, so any
member can ask to see them.

With `tor` set, the bridge reaches your mail server through Tor. With `"off"` it goes directly: then remove the two
`IPAddress` lines from the service file as well. Your server then sees the bridge's IP address and may write it into the
header of every mail, where the customer can read it. Look at the first mail, or tell the server to leave it out.

## 3. Name this machine for the bot

As in the Telegram guide, [step 4](setup_telegram.md#4-name-this-machine-for-the-bot), with another bot:

```json
{"provider": "email", "account": "noreply@example.org", "name": "<a name for the members>",
 "machine": {"key": "<the key's id from consulate_keys, not its secret>", "pk": "<the machine key>"}}
```

This vote is also the vote on the address. Another address later is another bot. The other words of
[step 2](#2-install-and-configure) need a vote of their own.

## 4. Set up

```sh
sudo -u molt-bridge molt-bridge setup --bridge --api-key-file KEYFILE
```

It asks for the mailbox password; nothing shows while you type. It asks the DAO whether it names this machine for this
address. Then it logs in at your server and names the sender and, as the recipient, the same address, but hands over no
mail. **Nothing is sent**, and nothing is stored before all of it is good. Delete KEYFILE afterwards.

| It says | Do |
|---|---|
| `The DAO voted another address for this bot than email.address.` | make both the same |
| `The mail server does not take this password.` | the login name is the whole address: does the server know it so? |
| `The mail server does not let this login send from the address: ...` | allow the login its own address, and `bounces` if set |
| `The mail server knows no mailbox for the failure reports: ...` | make the mailbox |
| `The mail server's certificate is refused: ...` | the name in `smtp` must stand in the certificate, and the authority must be a public one |
| `The mail server does not speak TLS 1.3, which is needed.` | turn it on at the server |
| `No TLS at the mail server: ...` | take port 465, not 587 or 25 |
| `mail server: connect: ...` | name, port or firewall; with Tor on, whether Tor runs |
| `mail server: ... the server answered 451 ...` | the server wants to be asked later |

From here on nothing leaves without a signing key.

## 5. The PGP key

There are two keys. The **main key** is the DAO's: it lies in the DAO's Vault and never on the bridge. The **signing key**
belongs to the bridge, holds for two years and is certified by the main key.

**Make an appointment:** the member and the operator do steps 1 to 3 together, on the phone. Until step 3 the main key is
only in the memory of the member's machine. That machine should have no swap or an encrypted one. No AI agent makes the key.

**Only on a machine whose accounts you all trust, and with the node running:** the command gives the seat's token and the main
key to whatever listens on that port.

| | Who | Does |
|---|---|---|
| 1 | Member | `molt-bridge pgp new --node 127.0.0.1:PORT --address noreply@example.org --name "Example"`, with the MCP port of their own seat. Gives `main.pub` to the operator. The command waits |
| 2 | Operator | `sudo -u molt-bridge molt-bridge pgp request main.pub`, in a folder that user may write to. Gives `request.pub` back |
| 3 | Both | read the signing key's fingerprint to each other. Then the member names `request.pub` to the waiting command. It writes `key.pub` and hands two deposits to the Vault |
| 4 | Members | vote on both deposits. Go on when both read `sealed` |
| 5 | Operator | `pgp accept key.pub`, then `pgp wkd` |

`pgp wkd` writes a folder `openpgpkey`. Put it on your web server as `https://example.org/.well-known/openpgpkey/`, and the
main key's fingerprint on your website. Then mail programs can find the key and people can compare it.

Without a Vault use `--backup FILE` in place of `--node`: the main key then lies in that file, under a passphrase, with one
member alone. Keep it offline.

## 6. Start

```sh
sudo -u molt-bridge molt-bridge doctor
sudo systemctl enable --now molt-bridge
```

| `doctor` checks | It means |
|---|---|
| `mail server` | TLS 1.3, certificate, login and sender address, as in `setup`. Nothing is sent |
| `signing key` | it signs a mail that nobody gets. Fails in the last 30 days: [new signing key](#new-signing-key-new-password) |
| `name`, `subject`, `closing line`, `answers`, `failure reports` | your settings, as the customer or the mail server gets them: compare with what the DAO voted |
| `mode` | always `send only` |

It does not look at DNS or at your website: step 1.3 does.

## 7. The first customer

`consulate_customers_add` with the bot and the address, then the vote. The card shows the address in full: compare it letter
by letter. A typing mistake sends mail to a stranger, with your DAO's name and signature on it. So **the first mail to a new
address holds nothing private**: it says who writes, why, and where to object.

A signature does not prove that the DAO sent the mail to the person who got it. Anybody can pass a signed mail on to somebody else, under another subject,
sender or recipient on the outside. The signature stays good, because it covers the text, the files and copies of these lines
on the inside, and not every mail program shows a difference. So write in the text whom it is for and what it is about.

Whoever objects: vote `blocked`, not `ended`. Then the address can never be added again by mistake.

## What `status` shows

| It shows | Do |
|---|---|
| `sending  nothing leaves - no signing key` | step 5 |
| `sending  nothing leaves - login refused - ...` | the password was changed at the server: `new-token`. The bridge tried once and does not try again, not after a restart either, or the server might lock the mailbox. If the password was right all along, give the same one again |
| `sending  nothing leaves - the signing key ran out, ...` | [new signing key](#new-signing-key-new-password) |
| `sending  failing for ... - connect: ...` | the server cannot be reached. The bridge tries again, up to 15 minutes apart |
| `waiting  REPLY not taken yet - next try in ...` | the server does not take this recipient now. All others go on |
| `uncertain  REPLY part 1 - Message-ID <...>` | the line broke after the whole mail was handed over. **It is never sent again by itself.** Look for the Message-ID in the server's log, then `resolve REPLY 1 sent` or `failed` |

What the members read about a refused reply: `no such mailbox`, or `the mail server refused the mail`. After five tries that
broke off: `the mail server broke off 5 times, nothing was sent`.

## New signing key, new password

- **Password:** change it at the server, then `new-token`. It works with the bridge running.
- **Signing key**, every two years, or on a new machine: `pgp request` with the public key customers have now. The members
  elect the same member as reader of the deposit `mail key ...`; that member runs
  `pgp certify --node 127.0.0.1:PORT --secret ID --current CURRENT.pub request.pub`. Then `pgp accept key.pub` and `pgp wkd`.
- **The bridge's machine was broken into:** [Operation](operation.md#the-machine-was-broken-into) says what to do, in which
  order. On the clean machine make a new signing key, and add `--revoke FINGERPRINT` of the old one to `pgp certify`.
- **The main key leaked:**
  1. The member runs `pgp revoke` with the public key customers have now. It ends the main key for good and writes
     `ended.pub`.
  2. The operator runs `pgp accept ended.pub`. From then on nothing leaves.
  3. Move the old folder `openpgpkey` away, run `pgp wkd`, and copy the new one onto the web server: now mail programs learn
     that the key has ended.
  4. Start again at step 5, and tell your customers.

## Undo

1. The members end the bot by vote. From then on nothing leaves.
2. `sudo systemctl disable --now molt-bridge`.
3. Delete the mailbox, or at least change its password. Take the DNS lines back if they were only for this.
4. End the key, while the bridge's folder still exists: steps 1 to 3 under *The main key leaked*
   [above](#new-signing-key-new-password). Do not just take the key off the web server: mail that was already sent carries its
   signature.
5. Then delete `/var/lib/molt-bridge` and `/var/lib/molt-bridge-key`, and their backups.

A mail that was sent cannot be called back.

## Test sheet

The first run with a real mail server. An ordinary build, not one with `testing`. Only addresses of your own as customers:
one on your server, one at each of two big providers, and one at a big provider that does not exist.

Never note a password, a real address or a text. Note only what the last column asks.

| Step | Do | Expected | Note |
|---|---|---|---|
| 1 | `setup` with a wrong password | `does not take this password`; asking `status` says it is not set up | seconds; does the server lock anything |
| 2 | `setup` with the right one, then look at the server's log | login, `MAIL FROM`, `RCPT TO`, `QUIT`; no mail in any mailbox | does the server take an envelope without a mail |
| 3 | `doctor` before the key exists | only `signing key` failed | |
| 4 | Vote a reply to your own address before the key exists | nothing leaves, `status` says `no signing key` | |
| 5 | Step 5 of the guide | `doctor` all `ok`; the waiting mail arrives | minutes until it arrived |
| 6 | Open that mail in Thunderbird | signature good after fetching the key; subject and closing line right; "Reply" goes to `reply_to` | |
| 7 | The same to both big providers, on their web pages | in the inbox, not in spam; SPF and DKIM `pass` in the full headers | inbox or spam |
| 8 | A reply with `Subject: ...`, line breaks, an umlaut, a line that begins with `From ` and one with a single dot, and two files | text and files as voted, signature good | |
| 9 | A reply to the address that does not exist | `accepted` in the DAO; the failure report reaches the person from step 1.2. If your server refuses at once: `no such mailbox` | which of the two |
| 10 | Files of nearly 20 MB | arrives, or `the mail server refused the mail` | your server's limit |
| 11 | Stop the mail server, vote a reply, start it after five minutes | `failing for ... - connect`, then the mail, once | |
| 12 | Change the password at the server, vote a reply | one refused login in the server's log, no second; after `new-token` the mail, once | |
| 13 | Vote a reply and restart the bridge at once, five times | each mail once, or `uncertain` and none again by itself | how many of each |
| 14 | Renew the certificate at the server | nothing to do at the bridge | |

**Stop the run** if a mail arrives twice, arrives without a vote, goes to another address or carries a bad signature: stop
the bridge, keep its folder and the server's log lines, and report which step it was.

**Undo each step:** 1, 2: nothing was stored or sent. 5: `pgp revoke`, or while nobody has the key, just begin again. 12: set
the old password again and run `new-token`. All of it: [Undo](#undo).
