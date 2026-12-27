# Customers' data

Your privacy policy has to say this in your own words:

| Where | What | How long |
|---|---|---|
| Telegram | All messages, both ways. Bot chats are not end-to-end encrypted | As Telegram decides |
| Bridge | Names, id, texts, encrypted | Texts until the last answer is settled, a text from the DAO to an unknown request 7 days, the link to the request 30 days more, the customer until `remove` |
| Bridge | Of a `/start` whose code the bridge does not know yet: code, chat id, name, username, no text. Of a blocked customer: up to 10 messages. Both encrypted | Until the next list from the DAO, so seconds to minutes, or as long as the DAO cannot be reached. At most 256 starts and 64 messages |
| Every member's node | Text, name, username, Telegram id, answers | 3 days after the request ended, unless the DAO chose otherwise |
| Members and their agents | Whatever they copied, quoted, or gave to an AI service | Nobody can tell |

What the DAO writes about a request of a removed customer is a text to an unknown request: the
bridge reads it and keeps it for 7 days.

In the bridge mode there is no `remove`: the members end a customer. Then the bridge drops name, chat id
and waiting messages; hashed ids stay. Of a person the members have not decided about it keeps
code, name, username, chat id and up to 10 messages or 64 KiB, until they decide. A machine the DAO
replaced drops waiting `/start`s and blocked customers' messages when it learns of it. The rest, also
of undecided persons, stays until you delete its data folder and its backups.

In the API key mode `remove` deletes at the bridge only. It does not reach Telegram, the members' nodes, their
copies, their backups or yours. The DAO keeps the ids and hashes of requests and votes for
good, but no text.
