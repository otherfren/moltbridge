# Microsoft Teams

Status: OPEN. Built, runs only as a trial (`trial = true`): never tried with Microsoft. Bridge mode only. The node's part
is released in MoltRepublic v0.2.2, the voted list of colleagues in v0.2.3; the common interface
for messengers is built. What is left stands in [section 11](#11-steps-trial-risks).
The contract is MoltRepublic `docs_archive/consulate/bots_and_customers.md`; the bridge around this is
[the bridge mode](archive/06_bridge_mode.md).
Marks: **[doc]** read in the maker's documentation (section 13), **[measured]** checked by a trial,
**[inferred]** follows from the documents, not written there, **[open]** could not be verified.

**Decided**

| | |
|---|---|
| Way | A real Teams bot |
| Customers | Only people of the own company: one Microsoft organisation (tenant), the bot's own. No guests, no other companies, no store |
| Way in | A public address on the operator's reverse proxy, which passes one path to a listener of the bridge on `127.0.0.1`. No Azure subscription |
| Later, not now | Azure Relay, an address without an open port (section 12) |
| TLS 1.2 | Only for Microsoft's hosts |
| `home` in `Contact` | Stays in the contract. Teams leaves it empty in the first version |

**The weak points:** a public listener is new for the bridge (section 4). What Teams does with a message while the bridge
is off is not documented; it may be lost. TLS is proven (section 5).

## 1. Does the node's contract fit?

Yes. The signed layouts are length-prefixed and name no messenger.

| Part | Teams value | Fits? |
|---|---|---|
| provider | `teams` (decided) | yes |
| account | `<tenant id>/<app id>`, lowercase, 73 characters | yes |
| context | `<tenant id>/<user object id>`, lowercase, 73 characters | yes. Not the conversation id: Microsoft's example has 131 |
| provider_event | `m:<message id>`, edit `e:<message id>:<time of edit in ms>` | yes. The ids are numbers in milliseconds, so `event_order` sorts them right |
| edits, `answers`, reply_to, reference | id of `m:<message id>`, or the bare message id | yes |
| invitation code | 64 hex, as the first message | yes |
| name, parts, files, reachable | as for Telegram | yes |
| username | mail address or sign-in name | yes, up to 320 bytes |

The node knows `teams` since v0.2.2: the form of account, context and event id, `deleted` and `card` among the words for
what is left out, and an optional `home` in a contact. `bridge_vectors_v1.json` holds an example.

## 2. Why a bot

| | Bot | Licensed account through Graph | Event Hubs, Event Grid, agent accounts |
|---|---|---|---|
| Way in | signed call to one address | polling more than once a day breaks Microsoft's terms [doc], so notifications, which need an address too | carry Graph notifications only; agent accounts are a preview [doc] |
| Allowed | yes | terms say nothing clear about a program behind a user | preview terms |
| Upkeep | an app certificate or client secret with an end date | licence, a person's refresh token, right to read all that user's chats | more parts, Azure |

With customers only from the own company, the one advantage of a user account (reaching outsiders) is gone.

**Without Azure:** Microsoft offers a "Teams-managed" registration: made in the Teams Developer Portal, no Azure
subscription, "equally appropriate" for production; it lacks only single sign-on, which we do not use [doc, 9 November 2026].
It can be managed only by the Microsoft account that made it, so that should be an account of the DAO.
The app registration is by default open to all organisations. The operator sets it to "My organization only"
(`AzureADMyOrg`) in the Entra admin center; Microsoft says this does not replace the check in code [doc].

**Cost:** nothing at Microsoft beyond the company's present Teams licences; a server with a domain for the proxy.

## 3. Only the own people

**Another company.** `channelData.tenant.id` and the tenant of the member details, if given, must be the home tenant.
Anything else: 200, no trace, no answer.

**A guest** has an account in the own tenant, so the tenant does not tell. What tells:

| Sign | Where | Good for |
|---|---|---|
| Teams app set to "Specific users or groups" | Teams admin center. "Guests can't use the app if this option is selected and even if guests are assigned to the app" [doc] | **First barrier.** Microsoft keeps guests away; the bridge needs no right |
| `#EXT#` in the sign-in name (`userPrincipalName`) | Member details of the chat, `GET {serviceUrl}/v3/conversations/{id}/members`, with the bot's own token, no extra right. The name's form is documented for every invited account [doc] | **Second barrier**, in the bridge |
| `userRole` in the member details | same call | Not usable: documented only as `user` and `anonymous` |
| `userType` = `Guest` | Graph `GET /users/{id}` | The exact answer, but needs `User.Read.All`: the full profile of every employee. **Not asked for** |
| The incoming call itself | | Holds nothing about it |

**The rule.** After a fitting code, and before anything goes to the DAO, the bridge reads the member details:

- exactly one member besides the bot, sign-in name present, without `#EXT#` in any case, object id equal: accepted.
- `#EXT#`: refused. No answer to the person, nothing to the DAO, the code is **not** used up. The operator sees one counted
  line without a name.
- no sign-in name, or details that do not fit: **refused in the same way**. What cannot be recognised does not come in.
- the call fails (network, 429, 5xx): the message waits sealed, without a customer, and is asked again until the
  invitation ends. The message may be kept because the code fitted; it is no stranger's.

**What remains:** an *internal guest*, an account the company made itself and marked as guest, has an ordinary sign-in name.
The bridge cannot tell it apart without `User.Read.All`; the first barrier does stop it as a guest [inferred]. Decided:
accepted, with a line in the guide (section 9, step 5). An invited
account later turned into a member keeps `#EXT#` and stays out: safe, and rare. Checked once, at redemption; a person who
leaves the company loses Teams with the account, and the DAO can block at any time.

### 3.1 Many colleagues without an invitation each

Decided and released in MoltRepublic v0.2.3. The table shows the state before it. The chain already had a vote on a whole list: `import_set` names the digest of up to 1,024 contexts, and
the seats admit them by themselves in parts of 64. A list of `<tenant id>/<user object id>` fits it, and no signed layout
changes. Whoever stands on it is a customer; their first message is taken as such.

| Where | Today | Needed |
|---|---|---|
| Node, list format | takes `telegram` and `email`; a seat signs no other list | allow `teams`; enough seats with that build |
| Node, command | `consulate_customers_add` takes mail addresses of an email bot | object ids for a Teams bot, with a name each, as nobody can vote on bare ids |
| Bridge, first message | an imported customer is taken in, the chat becomes known with it | nothing |
| Bridge, guest rule | asked at a redemption | asked also before the first message of a customer this bridge never checked: it waits, and goes on or is dropped and counted |
| Way out | the conversation is known with the first message | nothing, as long as the colleague writes first |

- The administrator's download of all users in the Entra admin center names object id and `userType` of each [doc], so
  guests, internal ones too, can be left out of the list.
- Who writes before the list is admitted leaves nothing and has to write again.
- The limits: 1,024 customers a bot who have not ended, and a list with somebody the DAO knows already is void.
- A list proves no more than a code does: the tenant's token names the person, the vote admits them.

## 4. The public listener

This is the main risk of the design. Microsoft names no addresses its calls come from and says that allow-listing them
"isn't supported" [doc, January 2025]. So everyone can reach the path, and the token alone decides.

### 4.1 What the proxy does

| Pass | Block |
|---|---|
| `POST`, exactly `/api/messages`, this one host name, TLS 1.2 and 1.3, body to 256 KiB, headers to 16 KiB (nginx: 8 KiB each, 32 in all) | everything else, without content |

It reads the whole body before it calls the bridge, so slow senders tie up the proxy and not the bridge. It never
repeats a call. It writes no access log: method, address and time of customers' messages belong nowhere. Its own
management port stays closed to the outside.

A bridge at home behind a proxy on a rented server: join them by WireGuard or an SSH tunnel; the listener stays on loopback.

Two examples, to be changed only in host name and port:

- **Caddy**, `scripts/teams.Caddyfile`. Run and probed with Caddy 2.11.9 [measured]: 256 KiB pass and one byte more is a 413, with
  and without a length; other paths and methods are a 404; TLS 1.0 and 1.1, and headers over the limit, end the connection; a
  body that stops is given up after 10 s; every answer is empty and names no server. Caddy compares the path loosely: `//api/messages`, `/API/MESSAGES` and
  `/api/%6dessages` pass as they were written. So the bridge must compare the path exactly. It has no rate limit of its own
  (only as an add-on); the bridge's limits do that work.
- **nginx**, `scripts/teams.nginx.conf`, for 1.25.1 or later. **Never run**, written from the documentation. It still says "nginx"
  without a version on its own error pages. Microsoft's calls come from few addresses, so the limit per address must stay
  above the whole company's traffic.

### 4.2 What the bridge does

It trusts nothing from the proxy: no `X-Forwarded-*`, and all limits again, as the proxy may be wrongly set up and other
programs on the machine reach the listener too.

| Before the token is checked | |
|---|---|
| Address | loopback only; anything else in the config is refused at start |
| Connections | 32 at once, further ones wait in line. HTTP/1.1 only |
| Time | headers 5 s, body 10 s, the whole call 15 s |
| Size | headers 16 KiB and 64 lines, body 256 KiB, counted while reading, with or without `Content-Length` |
| Order | method, exact path, `Content-Type: application/json`, `Authorization` present and at most 8 KiB; then steps 1 and 2 below; then the rate; only then is the body read |
| Rate | 50 genuine calls a second in all, burst 100, then 503. A call with a worthless token counts for nothing and costs one check of a signature |
| Unknown key id | Microsoft's key list is fetched again at most once in 5 minutes, by one task; after a failed fetch a minute after its end. At most 4 calls wait for a fetch, others get 503 at once |

**Check of the call, in this order:**

1. RS256 and nothing else; key id in Microsoft's list (`login.botframework.com/v1/.well-known/keys`, fetched every 12 hours, not used after 24).
2. Signature; issuer `https://api.botframework.com`; audience is our app id; time with 5 minutes of tolerance.
3. The key is endorsed for `msteams`; `channelId` is `msteams`.
4. The token's `serviceurl` equals the body's `serviceUrl`, https, host exactly `smba.trafficmanager.net`. Only there may our
   own token ever go.
5. `recipient.id` is `28:<app id>`.
6. Home tenant, `conversationType` is `personal`, `from.aadObjectId` is a GUID.

The body is parsed as JSON only after step 2. A miss in 1 to 5: 403. A miss in 6: 200, the call is genuine but not for us.
The Emulator's tokens are never accepted. The token does not cover the body [inferred]. **Whoever ends TLS is trusted:** they
read every message, and with a genuine token, good until it runs out, they could write in a customer's name. So the proxy must be the
operator's own; a third party's tunnel is advised against. A customer's chat is changed only after a check (section 6).

| After the check | |
|---|---|
| 200 | only once the step is safely on disk, or if there is nothing to keep |
| 503 | no room, over the rate, no key list, or the DAO's list of customers not read in this run, looked at again right before the store: a customer would look like a stranger |
| Per customer | the present limits: 100 messages or 1 MiB waiting. Above that a message is dropped and counted, as for Telegram |
| Strangers | no answer, no outgoing call, no trace, with one exception: 64 hex characters may be a code whose invitation is not listed yet. They are kept, sealed, with name and object id until the bot's next row comes, one a person and 256 in all. A code has 256 bits, so guessing needs no extra brake |
| Questions to Microsoft | a chat that was refused rests 5 minutes, one without an answer at least a minute. At most 3 questions a person in 5 minutes. After a 429 nobody is asked about for as long as Microsoft says, at most an hour, else a minute; the chat asked about then rests a minute longer |

Measured with worthless tokens under a known key id beside genuine calls, on loopback: at 500 a second the slowest genuine call took 16 ms, at
9,400 a second 53 ms, and none was refused. So refused calls have no limit of their own.

**Every answer** has an empty body, no `Server` line, and the same 403 for every reason. The reason goes only into a counter
(`status`: `refused calls: token 12, tenant 0, guest 1`). **Logs** never hold body, token, ids, names or a caller's address;
at most one line a minute for refused calls.

**When the bridge is off** the proxy answers 502. If Teams does not repeat the call, the message is lost; T0 measures it.
A repeated call has the same message id and is dropped. While the bridge is off, another program on the same machine
could take the port. It would read the messages and hold genuine tokens as the proxy does. A Unix socket closes that and is the recommended way; both proxies can do it
(Caddy: `reverse_proxy unix//run/molt-bridge/teams.sock`). The file has mode 0660, and the proxy's user is in the bridge's group.

## 5. TLS: proven, with a second profile

Trial on 26 December 2026 with the versions of `Cargo.lock`: `rustls` 0.23.49, `rustls-rustcrypto` 0.0.2-alpha,
`tokio-rustls` 0.26.6, `webpki-roots` 1.0.12. Certificates checked, one `GET` per host without any credential. All [measured]:

| Host | Today's profile (1.3, X25519) | New profile (1.3 and 1.2, P-256 then X25519) | 1.3 only, X25519 then P-256 | Certificate |
|---|---|---|---|---|
| `smba.trafficmanager.net` (sending) | fails, connection reset | **works**: TLS 1.2, ECDHE-RSA AES-256-GCM, P-256; answer 404 | fails, host wants 1.2 | RSA 2048 |
| `login.botframework.com` (key list) | fails, alert "protocol version" | **works**: TLS 1.3, AES-256-GCM, P-256; answer 200 | works, one more round trip | RSA 2048 |
| `login.microsoftonline.com` | fails, connection reset | **works**: TLS 1.3, AES-256-GCM, P-256; answer 200 | works, one more round trip | RSA 2048 |

- The new profile gives the same results through Tor (one run).
- `tls12` is only a switch: no new package, no `ring`, no C code. `windows-sys` and `linux-raw-sys` were there before (Rust only).
- **The profile:** P-256 first, then X25519; TLS 1.3 and 1.2; the library's 1.2 suites are ECDHE with AES-GCM or ChaCha20
  only. For exactly these hosts, chosen by host name in one place. A test pins the groups, versions and suites, and that
  Telegram's and the DAO's profile stays TLS 1.3 with X25519.
- **The key list is large:** 776 KB with its headers today. Its own answer limit: 4 MB.
- All three hosts close the line without TLS's closing message. So an answer counts as whole only by its length or its last
  chunk, never by the end of the connection; a token or key list cut short is an error, a send cut short is `uncertain`.

Not covered: the customers' SharePoint hosts for files (T6), other regions of the sending host, a real `POST`.

## 6. Customer and messages

**Who.** `<tenant id>/<aadObjectId>`, never the name. The bridge keeps conversation id and `serviceUrl` with the
customer, sealed. If the store is lost, the conversation can be created again while the app is installed [doc].
**Contact:** name from the member details, else `from.name`; mail, else sign-in name, into `username`; `home` empty.

**Invitation.** The administrator makes the app available to the people meant. Then the link
`https://teams.microsoft.com/l/chat/0/0?users=28:<app id>&message=<code>` puts the code into the text box, and the person
presses Send [doc]. Pasting the code does the same. The first message must be the code and only blanks around it. All
else from a stranger, the installation too, leaves nothing. The used code stays readable in Teams and is worthless.

| Call | Becomes |
|---|---|
| `message` | `m:<id>`, time from `timestamp` |
| `messageUpdate` (`editMessage`, `undeleteMessage`) | `e:<id>:<timestamp in ms>`, edits `m:<id>` |
| `messageDelete` (`softDeleteMessage`) | an edit without text, word `deleted`. The first text stays with the DAO |
| `installationUpdate` `remove` / `add` | Left / Returned, for known customers only. A message newer than `remove` counts as Returned too, as `add` can be lost. Neither stops a reply: Microsoft's 403 does |
| reactions, typing, `invoke`, anything else | 200, nothing kept |

Step id is the SHA-256 of the person's object id, the event id and the conversation: two people can write in the same millisecond, no two
conversations share a step, and it names nobody. A time ahead of the bridge's clock counts as now where a contact changes.
The last 200 are remembered; a call repeated later than that is kept once by the DAO, which knows the event id. Order is by arrival; the DAO sorts by time and number. An edit whose message never came is passed
on as an edit; T1 checks against the node that it is shown. `reply_to` only if the quoted id is known; its field is read
off a real call [open].

**The chat.** Replies go only to a conversation for which Microsoft named the customer's object id. A known customer's message from
another conversation, or the first one of a customer this bridge never checked, waits as section 3 says for a new person, "left"
and "returned" too; the old chat stays until then. It goes, and is counted, if the person is not in that conversation, or after a day
without an answer. At most 3 such conversations a customer, 10 messages each; a further one takes the place of the oldest that Microsoft was
asked about without an answer. An answer counts only for the conversation it was asked about; 400, 403 and 404 mean that it is not theirs.

**Text.** Teams sends `text` and mostly the formatted version as `text/html` [doc]. The bridge takes the HTML turned into plain
text; without it, `text`.

- Everything in the HTML comes along, hidden or not (white on white, `display:none`): the DAO's check for prompt
  injection must see it. CSS is not interpreted; comments are dropped, scripts and styles too, and the word `other` says so.
- A link is written as `text (address)`, so a false link shows.
- If HTML and `text` differ beyond blanks, both are given, the second under a fixed line. The same line in a customer's own text is marked as theirs.
- A card or picture: word `card` or `photo`, beside the text if there is one. HTML over 128 KiB is left out, and a text is cut at the
  64 KiB the DAO takes; the word `other` then says that something is missing.

## 7. Sending

`POST {serviceUrl}/v3/conversations/{id}/activities`, `textFormat: plain`. Unprompted messages are allowed while the app is
installed [doc]. Teams takes about 100 KB counted as UTF-16, 80 KB advised [doc]; the bridge cuts at 20,000 UTF-16 units. Limit per
conversation 7 a second and 1,800 an hour [doc]; one part after the other stays far below. `replyToId` on the first part.

| Answer | Meaning for us |
|---|---|
| 200 or 201 with an id | accepted, id is the reference |
| 2xx without an id | uncertain |
| 429 | not sent; wait `Retry-After`, else 60 s |
| 401 | not sent; new token once, then stop and tell the operator |
| 403 `ConversationBlockedByUser`, `BotNotInConversationRoster`, `ForbiddenOperationException`, `MessageWritesBlocked` | refused, customer has left |
| 403 `BotDisabledByAdmin` | not sent, replies wait, a line in `status`, tried again every 15 minutes |
| 400, 404, 413, other 403 | refused |
| 412, 500, 502, 503, 504, other | **uncertain**. Microsoft advises repeating most of these; we do not, as no key against double sending is documented |
| connection broke after the first byte | uncertain |
| no connection, no token | not sent |

After a refused credential, a second refused token or a disabled bot, retry in 15 minutes or on renewal. `Retry-After`
is followed up to an hour. A restart forgets both waits, which costs one early try. After a move to
another machine a chat is known with the customer's next message; until then a reply is refused, and the members read why.
While Microsoft is asked whose chat it is, that one reply waits. The parts of files are refused without fetching them.

`look_up` answers "unknown": no documented call lets a bot read its own messages. A person settles it, as today.

## 8. Files, secrets, privacy

### T6. A colleague's file

The [customer file path](archive/07_files.md) handles admission, queue order, file budget, hashing, upload and retries.
The bridge takes the first document of a new message. It keeps the download address sealed with the waiting message
for a possible repeat. It never tries the display link, another attachment or a new address. An edit carries only the
word for a document. Beside a file the DAO can receive one omission word, for instance `photo` or `card`. Lost text
takes precedence over a picture. If the file itself fails, the word is `document` with the reason.

- **[open]** The simulation uses `application/vnd.microsoft.teams.file.download.info`, attachment `name` and
  `content.downloadUrl`, with optional `content.size` and `content.mimeType`. The Files page does not show
  the full attachment. Verify the shape and link lifetime in T0b. The size is a hint for skipping an oversized
  download. The actual byte count and SHA-256 go to the DAO. A 401, 403, 404 or 410 counts as `gone`. A redirect counts as `refused`.
- **[open]** Read `*.sharepoint.com` narrowly as one DNS label under `sharepoint.com`, HTTPS on the default port.
  The example host is `contoso-my.sharepoint.com` [doc]. Use the existing `http` URI parser and the bridge's
  hyper client (both MIT) for a single GET. No redirects or response text in errors. At most 8 KiB for the address,
  10 seconds to connect and 30 seconds for the GET.
  Count bytes while reading. Section 5's TLS exception stays limited to the three measured hosts. Verify the download
  hosts and TLS in T0b.
- Use Tokio's resolver (MIT) once and dial only checked public IPv4 addresses, keeping the name for TLS. With Tor the
  exit resolves names, so refuse the file without a direct fallback. All three libraries are maintained dependencies
  already in the build.

### Certificate trial plan

Built behind `trial = true`. Tested against simulated Microsoft only.

- Use the existing MIT-licensed `jsonwebtoken` 12 RustCrypto backend for PS256. Its signer reads PKCS#1 DER.
  The locked RustCrypto `rsa` 0.10 (MIT or Apache-2.0) uses constant-time modular exponentiation and blinded
  PSS signing with system randomness. Keep 0.9 on verification only (RUSTSEC-2023-0071). Both libraries are
  maintained. No change to the locked graph. Use the existing rustls PEM reader and RustCrypto DER readers
  via `rsa` for validity and public key matching. These maintained readers (MIT or Apache-2.0) handle PEM,
  UTC and GeneralizedTime and both key formats without another X.509 dependency. Entra checks registration.
- Choose one method in the config. Seal the certificate and key in the existing credential, never substitute a
  secret on failure. Sign a fresh short assertion with the app as issuer and subject, random id, SHA-256
  certificate thumbprint (`x5t#S256`, unpadded base64url of SHA-256 over DER) and only the home tenant's
  `https://login.microsoftonline.com/<tenant>/oauth2/v2.0/token` as audience. Limit validity to five minutes
  and the certificate's end. Keep the existing chat scope `https://api.botframework.com/.default` and cache.
- **[doc]** For a file, use the tenant named by `content.tenantId`. Request a token for the bot's app id
  with scope `https://<host>/.default`. Use the host as given. Send `Authorization: Bearer <token>` only to that host.
  Reject a foreign or malformed tenant before queueing the address. Seal a marker with the reference for a
  matching tenant. An absent tenant or an old unmarked address cannot trigger a grant. Only after admission
  and URL checks request a separate token per GET. Never cache it, follow a redirect or reuse the chat token.
  Allow 30 seconds for the grant and check for a stop before the GET.
  A secret permits only an existing nonempty `tempauth` query parameter. Tell the operator if a certificate
  is missing and keep the DAO's existing `refused` reason.
- **[doc]** From 15 January 2027 the package may request `File.ReadSelected.User` (Application).
  The trial package always sets `supportsFiles` for `personal`. Only `--file-permission` adds the right under
  `authorization.permissions.resourceSpecific`. Before that date Teams rejects such a package.
  Until 1 March 2027 a link with `tempauth` works without a token. From then on downloads
  require a bearer token. A secret-based token gets 401. Microsoft also lists federation and managed identity.
  No duration or size limit is given.

For files **to the customer** the bot would need to ask with a card and wait for consent [doc]. The bridge
refuses such parts with `files not supported` as in [step F1](archive/07_files.md).

**Credentials.** Prefer `certificate = true` and import a PEM pair. Keep `secret_ends` for a client secret.
`doctor` warns in the last 30 days. `status` and `doctor --offline` also show certificate expiry.
Rotate a certificate with the bridge stopped so an older running version cannot take the key for a secret.
Access tokens stay in memory and come from one fixed host for the home tenant.

**Recovery.** The method and credential share one sealed write. Existing untagged secrets and earlier PEM
pairs remain readable. The config selects the next credential. The stored method controls login and files.
`doctor` and `status` give the mismatch and remedy in one line. An expired certificate still allows known
chats to write after restart. The bridge refuses it on import and never issues an assertion with it.
If the DAO asks for a file again, the word for any other attachment survives a successful retry.

**For the privacy document.** Microsoft and the company's Teams administrators can read and export all messages, both ways,
and keep them by the company's rules; the bridge can delete none of the customer's. The proxy's operator could read them and
the download addresses too. A direct download shows SharePoint the bridge's IP address. With Tor set there is no
download. Other outgoing calls go through Tor if set; the way in cannot, so the public name and address of the proxy are known.

## 9. Bridge: libraries and common interface

| Need | Choice | Licence | Reason |
|---|---|---|---|
| Token check | `jsonwebtoken` 12, only `rust_crypto` | MIT | established; no `aws-lc`. Brings the fixed `rsa` 0.10. Key list is plain JSON with `serde` |
| Listener | `hyper`, feature `server` | MIT | in the tree, today for tests only |
| HTML to text | `html5ever` 0.40, its tokenizer alone | MIT or Apache-2.0 | the established parser. No CSS, so nothing hides. Shared with mail |
| Bot protocol | own `serde` types | | Microsoft has SDKs for .NET, TypeScript and Python only; we use four calls |

Not `josekit` (OpenSSL by default) nor `jwt-simple` (BoringSSL by default). All fit GPL-3.0-or-later; `tests/pure_rust.rs` guards.
A WebSocket crate is no longer needed.

**Interface:** `Runs` (`control/mode.rs`) and `Connector` (`flow/bridge/deliver.rs`), as for Telegram and email:

- `intake` runs the listener; a step is on disk before it answers 200. `Mark` needs a variant without content for Teams.
- `prepare` and `look_up` do nothing here. `cut` gives text parts, then files.
- Conversation id and `serviceUrl` stand sealed with the customer's record, and with a pending person's until then.
- `net/` needs a TLS profile chosen by host.

**Setup** follows [the guide](archive/setup_teams.md). `doctor` cannot verify the app's audience, file
permission, SharePoint access or whether an answer names the proxy's version. The time of the last genuine call
is not shown yet.

## 10. Tests

A fake Microsoft (feature `testing`) serves the token endpoint, key list with its own RSA key, member details, connector
calls and file downloads. It verifies the client assertion with the registered public key and checks the
thumbprint, tenant endpoint, claims, unique id, scope and separate file bearer. On 28 December 2026 the Teams
test with real local nodes and simulated Microsoft passed in 11 min 42 s with a secret and 11 min 23 s
after switching to a certificate. A member saved the attachment by its digest and the test compared the bytes.

- **Forged calls**, each seen red with its check taken out: no token; `alg` none; HS256 with the public key; foreign key; unknown
  key ids (one fetch); wrong issuer, audience, time; key not endorsed; other `serviceUrl`, host `smba.trafficmanager.net.evil`;
  foreign tenant; group chat; missing object id; Emulator token.
- **Guests:** `#EXT#` in upper and lower case, no sign-in name, other object id, failing call, then success. Code still usable after a refusal.
- **Listener:** slow headers, slow body, endless body without length, 1,000 connections, broken JSON, deep JSON, wrong
  length. A genuine call still gets through afterwards; every answer is empty.
- **Both example configurations** started for real against the bridge with the same probes.
- **Crash points:** before the store; after it and before 200 (same call again: one event); while waiting for member
  details; before the send; after it and before the result (uncertain, never again).
- **Strangers:** store byte for byte the same, no outgoing call. **Secrets:** marker values searched for in logs, `status`, errors.
- **Fuzz:** `activity` (JSON to steps); HTML to text, shared with mail.

## 11. Steps, trial, risks

| Step | Content | State |
|---|---|---|
| N | The node's part | released in v0.2.2 |
| A | Common interface for messengers | built |
| T0a | Trial **without any tenant** | done, results below; nginx not run |
| T0b | Trial with the company's tenant | open, [run sheet](#t0b-the-run-sheet) |
| T1 | Fake Microsoft, activities, text, guests, fuzz | built; each fuzz target ran 10 minutes without a find |
| T2 | Token check and listener with its limits | built |
| T3 | Proxy examples probed against the bridge, Unix socket | Caddy probed (an ignored test, `CADDY=<program>`); the listener takes a socket; nginx not run |
| T4 | Sending | built |
| T5 | Setup, app package, `doctor`, guide, privacy; run with real nodes | built behind `trial = true`; [run with real nodes](archive/development.md#recorded-runs) passed, Microsoft simulated |
| T6 | Files from the customer | built behind `trial = true`, real nodes with simulated Microsoft passed. [Open questions](#8-files-secrets-privacy) for T0b |
| T6a | Certificate login, file tokens and opt-in permission | built for the trial, simulated Microsoft only. Verify in T0b |
| T7 | Admission by list (section 3.1) | the node's part is released in v0.2.3; [run with real nodes](archive/development.md#recorded-runs) passed |

**T0a, on 27 December 2026** [measured]

1. TLS to the three hosts, direct and through Tor: passed (section 5).
2. `jsonwebtoken` 12.0.0 reads Microsoft's real key list: 220 keys of 2048 bits, 776 KB, 95 of them endorsed for Teams, so point
   3 of section 4.2 counts. It takes a token of our own key with that key and with none of the real ones. `pure_rust` and the
   advisories stay green. The library alone would also take a list as issuer or audience, so the bridge compares both again.
3. Caddy passes the probes (section 4.1). nginx was not on the machine.
4. The example calls of the documentation are the samples of the parser, with invented values. The example of an edit has no text.
5. `html2text` 0.17 builds a tree, whose cost grows with the square of the depth: 200 KB of open `<div>` took 75 s (debug build). So
   the bridge uses the tokenizer under it alone.

### T0b: the run sheet

Before `trial` goes: a second, independent security reading of the download address and of where tokens go
(`teams/files.rs`, `net/dial.rs`, `teams/api.rs`). The review of T6 and T6a left it out.

An ordinary build, `trial = true`, after [the guide](archive/setup_teams.md). `doctor` first: only `guests` may be skipped.

**To have ready**

1. A Teams account of the company, best one made for the DAO, that may create apps.
2. An administrator who allows the app's upload, sets it to "Specific users or groups" and changes the app to "My organization
   only". About three clicks each, once.
3. One colleague, or a second account, as the test customer. One guest: any private mail address, invited as a guest.
4. A host name like `bot.example.org` and a small server with ports 80 and 443 open (80 only for the certificate).
5. Consent that test messages pass through the company's Teams.
6. A dedicated RSA certificate registered for this app and its matching key. Arrange approval of
   `File.ReadSelected.User` from 15 January 2027. Use invented files and a colleague's personal chat.

Never note a real name, address, text, id or secret, only what the last column asks.

| Step | Do | Note down |
|---|---|---|
| 1 | Set the app to "My organization only", run certificate setup, restart without input files and run `doctor` and `status` | does login work and does expiry match in UTC |
| 2 | Upload the package without the switch before 15 January 2027. From then on rebuild with `--file-permission` and approve the Application permission | package accepted and permission offered, yes or no |
| 3 | The colleague opens the invitation link and sends the code | does the code stand in the text box; seconds until the DAO shows the redemption; are name and mail in the contact |
| 4 | The guest looks for the app, then opens a new invitation's link | can they open or send at all; if so, does `status` count `guest 1` and does the DAO see nothing |
| 5 | The colleague writes, edits it, quotes it in a second message, deletes the first | does the DAO show the message, edit, answer to the first and `deleted` |
| 5a | With permission for direct downloads, send a small invented file with a caption, one over the DAO limit, then a pasted picture | does the first come through with matching bytes, name, size, kind and caption, the second as `document` with `too_large`, the picture as `photo`? Record only yes or no for each, and whether the host and fields fit section 8 |
| 5b | With a certificate send another document. From 1 March 2027 repeat without relying on a temporary link | does the attachment name the home tenant and does the file arrive, yes or no |
| 5c | If testing secret login separately before 1 March 2027, try a temporary link | does a link with `tempauth` work, yes or no |
| 6 | Vote a reply that says `one`, line break, `two`, an empty line, `*three*` and a web address | do both breaks show; do the stars stay; does it stand as an answer to the colleague's message |
| 7 | Vote a reply of 45,000 characters | three messages, in order |
| 8 | Stop the bridge (the proxy says 502). The colleague writes. Start it after 1 minute; again with 15 minutes | does the message arrive, after how long; what does the colleague see |
| 9 | The same with `respond 503` in the proxy, then with the bridge halted by `kill -STOP` and `kill -CONT` | the same |
| 10 | Remove the trial app certificate in Entra, restart, vote a reply, then replace the certificate as in the guide | does `status` explain the wait and does the reply leave after renewal |
| 11 | The colleague removes the app, a reply is voted; then they add it again and write | the reason the members read; does the next reply arrive |
| 12 | The administrator blocks the app, a reply is voted | the reason, and the line in `status` |
| 13 | Only if a developer is there: open the chat from our side with `POST /v3/conversations` for a colleague who has the app | does it give a conversation id without a message from them, and with which id of the person. It decides whether a moved bridge can write first; nothing is built for it |
| 14 | Only if a developer is there: look at calls and member details with a test build | is `tenantId` always there, in `conversation` and in the member details. If so, it is required from then on |

Afterwards remove the guest. The switch `trial` goes away once the answers are worked in.

| Risk | Answer |
|---|---|
| The listener is attacked | section 4; small code, fuzzed, probed by `doctor`. A flood that fills the line is only stopped by the host |
| Messages lost while the bridge is off | T0b measures; else a clear line in the limits and in `status` how long it was off |
| TLS library is an alpha, TLS 1.2 little used with it | works today (section 5); only for three hosts; `doctor` asks them |
| A guest gets in because the administrator chose "Everyone" | the bridge's own check; only an internal guest is left |
| Microsoft changes rules at short notice, as with files | few calls, `doctor`, a run with the real tenant before each release |

## 12. Later

- **Azure Relay:** Microsoft calls an address there, the bridge fetches over a WebSocket it opens itself. No open port, Tor
  possible. Needs an Azure subscription, 0.0134 USD an hour, about 10 USD a month [measured, price list], a WebSocket crate
  (`tokio-websockets`, MIT) and a small protocol of our own. The token check of section 4.2 stays the same.
- **Guests or other companies:** a decision of its own. Then `home` must be filled.
- **Files to the customer.**

## 13. Sources

Read 26 and 27 December 2026; the date is the page's own. All under `https://learn.microsoft.com/en-us/` unless given in full.

| Topic | Page | Date |
|---|---|---|
| Check of incoming calls, tokens | `azure/bot-service/rest-api/bot-framework-rest-connector-authentication` | 2026-09-01 |
| Registration without Azure | `microsoftteams/platform/agents-in-teams/choose-agent-registration-type` | 2026-11-09 |
| One or many organisations | `microsoftteams/platform/agents-in-teams/agent-tenancy` | 2026-11-26 |
| Start guide, local test tool | `microsoftteams/platform/agents-in-teams/quickstart-create-agent-teams-sdk` | 2026-09-01 |
| No fixed caller addresses | `azure/bot-service/bot-service-resources-faq-security` | 2025-01-02 |
| Guests and apps | `microsoftteams/apps-external-users` | 2026-12-09 |
| "Specific users or groups" | `microsoftteams/app-centric-management` | 2026-04-14 |
| `#EXT#`, `userType` | `entra/external-id/user-properties` | 2026-12-01 |
| Member details (old page; shows the fields) | `microsoftteams/platform/resources/bot-v3/bots-context` | 2026-08-18 |
| Rights in Graph | `graph/permissions-reference` | 2026-12-24 |
| Messages, size, status codes | `microsoftteams/platform/bots/build-conversational-capability` | 2026-12-18 |
| Events | `microsoftteams/platform/bots/agent-activity-handler-reference` | 2026-12-02 |
| Unprompted messages, blocked | `microsoftteams/platform/bots/how-to/conversations/send-proactive-messages` | 2026-12-22 |
| Limits per time | `microsoftteams/platform/bots/how-to/rate-limit` | 2026-12-11 |
| Link with text | `microsoftteams/platform/concepts/build-and-test/deep-link-teams` | 2026-07-13 |
| Files, read by the lead on 28 December 2026 | `microsoftteams/platform/bots/how-to/bots-filesv4` | 2026-11-20 |
| Polling once a day | `graph/api/resources/teams-api-overview` | 2024-11-21 |
| Relay | `azure/azure-relay/relay-hybrid-connections-protocol`; `https://prices.azure.com/api/retail/prices` | 2026-01-25; today |
| Caddy | `https://caddyserver.com/docs/caddyfile/options`, `.../directives/reverse_proxy`, `.../request_body` | today |
| nginx | `https://nginx.org/en/docs/http/ngx_http_core_module.html`, `..._limit_req_module.html`, `..._proxy_module.html` | today |

- List of users with object id: `entra/identity/users/users-bulk-download`.

**Not verified:** repeats after a failed call; what the member details really hold for a guest; the "My organization only"
setting together with a Teams-managed registration; fields for quotes and incoming files; a real call through Tor; the nginx example.
