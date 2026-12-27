# For the members of the DAO

How requests from the Telegram bot look in the Consulate, and what to do with them.

## A bot in the bridge mode

| To | Tool | Vote |
|---|---|---|
| see the customers and what they wrote | `consulate_customers`, `consulate_customer`; in the app Consulate, **Customers** | no |
| answer | `consulate_reply` with the customer, the messages it closes, a text, files | yes |
| close a message without an answer | `consulate_discard` | yes |
| attach a file to a reply | `external_file_add`, then its `file` into `files` within the hour | no |
| save a customer's file | `external_file_save` | no |
| stop a customer at once, for up to 3 days | `consulate_hold` | no |
| block, end or let back in | `consulate_customer_set` | yes |
| invite | `consulate_invite_create`, then `consulate_invite_reveal` | yes |

- The customer is told nothing of a block, an end or a discarded message.
- A customer has 5 open messages by default; more wait at the bridge.
- A reply leaves while more than half of the seats are online. While one is away it can take ten
  minutes more.
- After ending a customer, wait a minute before giving them a new invitation.
- An agent sees a text or a file only after the check passed it, or a member let it through at
  that seat (`check_release`).

## A bot in the API key mode

- A request shows the text, and as JSON who wrote it: name, username, Telegram id, time. An
  edited message is a new request that names the old one in `edits`.
- **Discard** a request that needs no answer. The customer is told nothing.
- To write without being asked, send a message that **refers to** one of the customer's
  requests: `consulate_send` with `about`. Without it the bridge cannot know whom you mean.
- Write the answer as text. An answer of JSON alone is not delivered.
- A request without text and with `"kind": "delivery"` comes from the bridge: an answer
  failed, may not have arrived (`uncertain`), or was deleted before the bridge read it
  (`expired`). Answer or discard it; nothing goes to the customer. To try again, send a
  message with `about`.
- While a member is offline, an answer can take ten minutes more.
