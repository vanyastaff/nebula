# nebula-plugin-postgres

The first-party **`postgres`** plugin: a PostgreSQL database as a resource, and
the actions that read and change it.

| Key | Kind | What it is |
|-----|------|------------|
| `postgres.database` | resource | One database: its address, limits, login and shared connections |
| `postgres.query` | action | One statement that only reads |
| `postgres.execute` | action | One statement that may change data |

The login is a credential of the type `basic_auth` from the plugin `core`, which
this one depends on.

## `postgres.database`

Every run that uses the row shares its connections.

| Setting | Default | |
|---|---|---|
| `host` | required | Name or address of the server |
| `port` | `5432` | |
| `database` | required | Name of the database |
| `tls` | `verify` | `verify`: the certificate has to be valid for the host. `encrypt`: any certificate. `off`: no encryption |
| `extra_root_certificates_pem` | none | For a private certificate authority, with `verify`. A server's own self-signed certificate works too, unless it is marked as an authority (`CA:TRUE`) |
| `statement_timeout_ms` | `30000` | One statement, at most `240000` |
| `max_result_bytes` | `1048576` | One answer as JSON. A larger one fails the node |

The credential slot `login` has to be filled. A changed login gets new
connections, and the statements that run finish on the old ones.

The size of the pool is a setting of the row's topology, such as
`"topology": {"max_size": 5}`; the default is ten connections for each worker. A
connection is opened when a node needs it, closed after five idle minutes, and
asked whether it is alive before it is used again.

A connection is reset (`DISCARD ALL`) before another node gets it: no setting,
temporary table, advisory lock or `LISTEN` reaches the next one. So the row needs
the server itself or a pooler in session mode. One in transaction mode, such as
PgBouncer's `transaction`, does not work.

## `postgres.query` and `postgres.execute`

Both take the same input:

```json
{
  "sql": "SELECT id, total FROM orders WHERE customer = $1 AND created_at > $2",
  "parameters": ["Ada", "2026-01-31T00:00:00Z"]
}
```

`sql` is one statement and takes no expression. Values go into `parameters`,
which take expressions as usual, and are sent apart from the SQL. A value can
therefore not change what the statement does.

| Action | Output |
|---|---|
| `postgres.query` | `{"rows": [{"id": 1, "total": "12.50"}], "row_count": 1}` |
| `postgres.execute` | `{"affected": 1, "rows": []}`; `rows` are those of `RETURNING` |

Each statement runs in a transaction of its own. That of `postgres.query` is
`READ ONLY`, so the server refuses a change, also one inside a function. For a
real guarantee give the row a login that may only read. Statements that cannot
run in a transaction, such as `VACUUM`, fail, and `COPY` is not supported.

### Types

| PostgreSQL | JSON |
|---|---|
| `bool`, `int2`, `int4`, `int8`, `oid`, `float4`, `float8` | boolean or number. A program that reads JSON numbers as doubles rounds an `int8` beyond 2^53: cast it to `text` |
| `numeric` | text such as `"12.50"`, because a number would be rounded. A parameter may be a number |
| `text`, `varchar`, `char`, `citext`, `name`, `xml`, enums | text |
| `json`, `jsonb` | the value itself |
| `uuid`, `date`, `time`, `timestamp`, `timestamptz` | text such as `2026-01-31T08:30:00Z`. A `timestamptz` parameter needs its offset |
| `bytea` | Base64 |
| arrays and domains of these | list, or the value |

`NaN`, `Infinity` and `-Infinity` are texts. For any other type go through text:
`column::text` in the answer, `$1::text::interval` for a parameter. Two columns of
an answer need different names.

### When it fails

| What happened | Result |
|---|---|
| The SQL or the parameters are wrong | The node fails and names the field, with the character the server points at. Nothing ran |
| A constraint, a missing right, a too large answer | The node fails. The transaction was rolled back |
| A deadlock, a conflict, the statement timeout, a lost connection | The same, and a node with a retry policy runs again |
| The connection is lost during the `COMMIT` | The node fails and is not repeated, because nobody can tell whether the change was made |
| The server cannot be reached | The nodes wait for a short time while one at a time tries again, then they fail and may be repeated |

An error names the SQLSTATE and says what it means. It never quotes the server,
whose texts can hold data.

A statement that has begun is finished, also when its execution is cancelled; the
statement timeout bounds it.

A finished `postgres.execute` is recorded with its output, so it does not run
twice when a worker stops after it. That is why its `rows` are limited to 1 MB,
whatever `max_result_bytes` says.

## Security

- A row connects to public addresses only, checked on the address itself.
  Otherwise everyone who may create a resource could try the databases in the
  network the worker runs in. `NEBULA_POSTGRES_PRIVATE_NETWORK=allow` on the
  server and on `nebula-worker` lifts that. It is apart from
  `NEBULA_HTTP_PRIVATE_NETWORK`, so opening databases does not open HTTP services.
- The login goes to the host of the row, and a credential with a list of hosts
  is refused for any other.
- With `encrypt` or `off` somebody between the worker and the server can read and
  change the data. Use them only in a network you trust.
- SQL, parameters and rows are never logged.
- `sqlx` reads the client certificate and startup options of the process
  (`PGSSLCERT`, `PGSSLKEY`, `PGOPTIONS`). Do not set them for a worker unless every
  row may use them. Password files are not read.

## Limits

One statement in one node: a transaction over several nodes is not possible.
Write several changes as one statement (`WITH … INSERT … RETURNING`) or as a
function of the database. An answer is read whole, not as a stream.

## Tests

`tests/statements.rs` needs a server and a login that may create roles and
schemas:

```bash
DATABASE_URL=postgres://postgres:postgres@localhost:5432/nebula_test \
  cargo nextest run -p nebula-plugin-postgres
```

Without `DATABASE_URL` its tests return early. CI runs them in the job
`postgres-conformance`.
