# Known limits

- One bot, one DAO, one key, private chats. In the API key mode text only: of a photo or file
  the DAO sees only that there was one, and its caption. In Telegram bridge mode files go both ways: a
  customer's up to 5 MB and what the DAO voted, a reply's up to 20 MB each. An album arrives as
  single messages. The [Teams trial](setup_teams.md#files-from-colleagues) takes the first file of a new
  message only, with the same incoming limit. No file downloads over Tor and no files in replies.
- A customer can exchange a photo or file by editing the message. The bridge brings no file of an
  edit: the members see the new caption and the word for the kind, and the file they have is the
  first one.
- A slow file, up to 180 seconds, holds up other customers' messages and replies that long. A round
  brings one customer's file, so between two of them all else has its turn.
- Two open requests and a quarter of the hourly limit per customer. More waits, up to 100
  messages or 1 MiB; what comes on top is dropped and counted in `status`.
- [Storage pressure](operation.md#storage) pauses intake at 90% of the budget or below
  64 MB free. A batch can cross a limit. A failed write still ends the bridge.
- Telegram drops updates after 24 hours, including during a storage pause. If the bridge is down for
  longer than the DAO keeps closed requests, answers are lost.
- A customer's answers arrive in the order the DAO decided them. If one cannot be read for more
  than 10 minutes, as in a longer outage of the node, the order can change.
- Telegram offers no safe repeat. After a broken connection the bridge does not send again,
  it asks you.
- An answer that was sent cannot be recalled, also if the DAO changes its mind.
- A paused Consulate takes no requests and releases no answers. Messages wait in the
  bridge, up to ten minutes longer than the pause.
- Bridge mode: with a small `polls_per_min` everything is slow, also what has a budget of its own.
  At 1 a minute a round comes about every 160 seconds, and a raised budget is noticed after some
  minutes.
- Bridge mode: what a person writes right after `/start` is lost if the bridge did not know the code yet
  (an invitation voted seconds before). The start itself is not lost.
- Bridge mode: more than 256 starts with unknown codes, or more than 64 messages of blocked customers,
  between two lists from the DAO push out the oldest. `status` counts them.
- Bridge mode: a `/start` sent before the bridge has heard that this customer was ended is lost, and
  the bridge says nothing to the person. Sent again after the next look at the customers, 30 seconds
  later or more with a small `polls_per_min`, it works.
- Email only sends. An answer, an objection or a failure report reaches the bridge never: a person has to read them.
- Email needs TLS 1.3 and port 465 at your server.
- A mail whose last answer from the server was lost stays uncertain until the operator says what became of it. The
  customer's next mails wait that long.
- A signed mail can be passed on to somebody else under another subject, sender or recipient on the outside. The signature
  covers the text, the files and copies of these lines on the inside; not every mail program shows a difference.
- `doctor` does not see SPF, DKIM, the server's name in DNS or the key on your website.
