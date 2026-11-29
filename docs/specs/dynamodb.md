# DynamoDB backend

Status: built (`crates/chuck-store-dynamodb`). Passes the whole store contract on DynamoDB Local and on real DynamoDB.

Pick it with `CHUCK_STORE=dynamodb` and `CHUCK_DYNAMODB_TABLE=<name>`. The region and credentials come from the usual AWS
settings (`AWS_REGION`, `AWS_PROFILE`, a Lambda's or instance's role). `CHUCK_DYNAMODB_CREATE=1` creates the table and its
indexes if they are missing, with on-demand billing; otherwise create it yourself (layout below). Files are not in DynamoDB:
use a `BlobStore` (the local folder today; S3 is the next piece for Lambda).

## Decisions

1. **One table, one partition per owner.** Every item of an owner has `pk = O#<owner>`; the sort key says what it is.
2. **Search, ordering and paging happen in the service, not in DynamoDB.** A unit of work reads the owner's cards, files and
   rules (one query per kind) into the same `WorkingSet` the in-memory backend uses, and answers every question from it. That
   is how prefix search, display order and cursors behave exactly as on SQLite. The cost is that each request reads all of the
   owner's cards. That is fine at personal-note sizes (hundreds to a few thousand cards); a user with tens of thousands would
   want a search index (OpenSearch) and stored ordering keys, which this layout leaves room for.
3. **A unit of work is one transaction of at most 99 changed items**, plus the owner's revision. Commit writes only the items
   that changed. A change bigger than that (re-applying rules to more than 99 cards, say) is refused with a clear message
   instead of being split into pieces that could half-succeed.
4. **Safe across servers.** Every commit moves the owner's revision on, on condition that it is still the one read. Two
   servers changing the same owner at once: one wins, the other gets `Conflict` (409, "someone else changed this at the same
   time"), never a silent overwrite. Within one server, units of work for the same owner take turns, so they never conflict
   with each other.

## Items

| pk | sk | what |
| --- | --- | --- |
| `O#<owner>` | `N#<id>` | a card, with its tags |
| `O#<owner>` | `A#<id>` | a file on a card |
| `O#<owner>` | `R#<id>` | an auto-tag rule |
| `O#<owner>` | `F#<id>` | one accepted or dismissed tag suggestion |
| `O#<owner>` | `T#<channel>#<hash>` | somewhere to send reminders |
| `O#<owner>` | `V` | `rev` (the revision above) and `tv` (changes when card text changes; tag models are rebuilt) |
| `U` | `<id>` | an account |
| `S` | `<key>` | a server setting (the push signing key) |

Two sparse global indexes:

- `due` (`due_pk`, `due_sk`): only cards with a pending reminder, by time. The reminder sender reads this instead of every card.
- `files` (`file_pk`, `file_sk`), projecting `blob_key` and `thumb_key`: only attachments. The file sweeper reads this to know
  which files are in use.

## Limits and costs

- **Reads per request**: every card request reads the owner's cards, files and rules. Each is a consistent query, so one
  request costs roughly (owner's data size / 4 KB) read units. On-demand pricing makes that a fraction of a cent for normal use.
- **Index lag**: the `due` index is updated shortly after a write, not with it, so a reminder can be sent a second or so late.
  Moving a reminder on checks the card itself, so the index can never cause a reminder to be sent twice or moved wrongly.
- **Listing owners and the tag tools** (`chuck eval-tags`) scan the table. They are for operators, not requests.
- **Deleting an account** deletes its items in batches of 25. If it fails part way the account stays `deleting` and the same
  call finishes the job, as on SQLite.

## Testing

`cargo test --test dynamodb` runs the whole store contract (all 19 conformance cases), a crowd of 60 concurrent requests, and the
two-servers conflict check:

- on **DynamoDB Local** when it is present (`scripts/dynamodb-local.sh` downloads it into `target/dynamodb-local`; it needs Java
  17 or later), started in memory on a free port; about 10 seconds;
- on **real DynamoDB** with `CHUCK_DYNAMODB_TEST_AWS=1 CHUCK_DYNAMODB_TEST_ACCOUNT=<account id>`: it checks the credentials
  belong to that account before creating anything, makes a new table, and deletes it at the end whether the cases pass or not;
  about 3 minutes;
- otherwise it says why and passes (`CHUCK_REQUIRE_DYNAMODB=1` makes that an error).
