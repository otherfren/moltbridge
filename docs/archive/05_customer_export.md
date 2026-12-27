# Customer export, version 1

Status: AGREED with MoltRepublic 2026-12-25, `export` built. The list that `molt-bridge export` writes and a vote of the
DAO binds by its digest (MoltRepublic `docs_archive/consulate/bots_and_customers.md`, "Migration").

## Digest

`SHA-256` over these fields, each as its length in 4 bytes, little endian, and then its bytes.

| Field | Bytes |
|---|---|
| tag | `molt-customer-export-v1` |
| salt | 32 random bytes, new for each export |
| provider | `telegram` |
| account | the numeric bot id as text |
| made_at | Unix seconds, 8 bytes, little endian |
| count | number of customers, 4 bytes, little endian |
| for each customer | context, state, reachable, name, username |

| Of a customer | Bytes |
|---|---|
| context | the chat id as text: decimal, no sign but `-`, no leading zero |
| state | one byte: 1 `active`, 2 `blocked` |
| reachable | one byte: 0 if the customer left the bot, else 1. Of a blocked one the bridge does not know: 1 |
| name | first and last name with one space between, UTF-8 as the messenger gave it, not normalised; may be empty |
| username | without `@`; empty if there is none |

- **Order:** by the bytes of the context, so `1000000007` comes before `99`. A context stands there once.
- **At most** 1,024 customers, 1,024 bytes of a name, 64 of a username. A longer name is cut at a character, a
  username that does not fit is left out.
- **Why a salt:** the digest stays on the chain for good. Without a salt somebody could try out ids and
  names of a short list against it.

## File

JSON, mode 0600, as it holds names. A reader refuses another `format`, an unknown or missing field, a wrong
order, a doubled context or a value over its limit, and trusts only the digest it computed itself. JSON has no
part in the digest, so blanks and the order of fields do not matter.

## Test vector

```json
{
 "format": "molt-customer-export-v1",
 "salt": "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
 "provider": "telegram",
 "account": "110201543",
 "made_at": 1798200000,
 "customers": [
  {
   "context": "1000000007",
   "state": "active",
   "reachable": false,
   "name": "Ann",
   "username": null
  },
  {
   "context": "5000000001",
   "state": "active",
   "reachable": true,
   "name": "Zoë Beispiel",
   "username": "zoe_example"
  },
  {
   "context": "99",
   "state": "blocked",
   "reachable": true,
   "name": "",
   "username": null
  }
 ],
 "digest": "1a6133e49b30142c14ce2d29e955fa8f2f9bd9a91063f4862039ed786553f6b3"
}
```

The bytes that are hashed, 223 of them:

```text
170000006d6f6c742d637573746f6d65722d6578706f72742d763120000000000102030405060708090a0b0c0d0e0f10
1112131415161718191a1b1c1d1e1f0800000074656c656772616d0900000031313032303135343308000000c05a2e6b
0000000004000000030000000a000000313030303030303030370100000001010000000003000000416e6e000000000a
00000035303030303030303031010000000101000000010d0000005a6fc3ab20426569737069656c0b0000007a6f655f
6578616d706c65020000003939010000000201000000010000000000000000
```

SHA-256: `1a6133e49b30142c14ce2d29e955fa8f2f9bd9a91063f4862039ed786553f6b3`
