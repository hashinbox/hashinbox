# Architecture

These are the boundaries to follow when changing Hashinbox. Existing code may not yet follow all of them.

## Where code belongs

- [`packages/`](../packages/): tools an unrelated project could use, such as decimal arithmetic or database connections. No SDK or app dependencies.
- [`sdk/`](../sdk/): wallets, chain clients, indexing and triggers. The SDK defines the storage interfaces it needs; it does not choose a database.
- [`apps/`](../apps/): the server connects the SDK to storage, workers and HTTP.

## Inside the server

- **`main`** wires the database, chain services, workers and HTTP server together.
- **HTTP handlers** check permissions, validate requests and return HTTP responses. For a simple lookup, the handler calls the model; the query stays in the model.
- **Models** own their data and queries. A leg knows its amount; the collection sums outgoing amounts per wallet and asset.
- **Use cases** coordinate models and services. For example, recording a payment checks spendable funds, saves the payment and starts tracking its transaction ID. No single model owns that whole operation.

## Ledger writes

- The use case chooses what to lock; the database enforces the lock. Writers for the same chain and network must take the same ledger lock **before** reading the balance they will act on. If several locks are needed, take them in a consistent order.
- Check funds and record the pending payment, its legs, its transaction index and the job's progress on one connection, in one transaction. If any step fails, roll back the whole write.
- Sign before opening that transaction. Broadcast after it commits. Never hold the ledger lock across a node call.

See [Core concepts](concepts.md) for balance, payment and reorg rules.
