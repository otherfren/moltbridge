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
replaced keeps what it has, waiting `/start`s and blocked customers' messages included, until you
delete its data folder and its backups.

## Teams

- Microsoft and your Teams administrators can read and export all messages, both ways, and keep them by your company's
  rules. The bridge can delete none of them.
- The bridge also keeps, encrypted, the id of the chat and Microsoft's address for it, until the members end the customer.
- When somebody sends a good code, the bridge asks Microsoft for name, mail address and sign-in name, to keep guests out. A
  guest leaves nothing.
- Your proxy sees each incoming message, including any download address. The address can give access to a file.
  Keep it out of logs. The examples write no access log.
- The bridge seals the app certificate and private key or the client secret in its store. Backups include the
  sealed credential. The bridge sends Microsoft a signed assertion for certificate login. The key stays local.
- For a file, Microsoft learns the app, tenant and requested SharePoint host. Only that host gets the file
  token. Access tokens stay in memory. A chat token goes only to the chat service. A secret-based setup
  can use a temporary download address without a token while Microsoft accepts it.
- The bridge keeps the address, tenant check and file details encrypted while the message waits. It holds the bytes in memory
  for transfer. SharePoint sees the bridge's IP address on a direct download. With Tor on, files are refused.
- The DAO receives the file, its name, type, size and digest. Members can save copies. The bridge cannot remove
  the original from Microsoft or recall copies.

## Email

- A mail is signed, not encrypted: every mail server on the way can read it, and the customer's provider keeps it.
- Your mail server sees every mail and writes sender, recipient, time and Message-ID into its log. How long, you decide there.
- Without Tor your mail server sees the bridge's IP address, and may write it into the header of the mail, where the customer
  reads it.
- Failure reports come to your mailbox and can hold the mail's text.
- The bridge keeps the customer's address, encrypted, until the members end the customer. It keeps no text of a mail and puts
  no copy into the mailbox.
- The DAO's name, the address and the public key are public on your website. A signature proves for good that the DAO wrote
  the mail.

## In the API key mode

In the API key mode `remove` deletes at the bridge only. It does not reach Telegram, the members' nodes, their
copies, their backups or yours. The DAO keeps the ids and hashes of requests and votes for
good, but no text.
