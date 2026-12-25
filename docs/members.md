# For the members of the DAO

How requests from the Telegram bot look in the Consulate, and what to do with them.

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
