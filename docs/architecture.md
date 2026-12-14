# Architecture

## Where code belongs

- [`packages/`](../packages/): tools an unrelated project could use, such as decimal arithmetic or database connections. No SDK or app dependencies.
- [`sdk/`](../sdk/): wallets, chain clients, indexing and triggers. The SDK defines the storage interfaces it needs; it does not choose a database.
- [`apps/`](../apps/): the server connects the SDK to storage, workers and HTTP.

## Inside the server

- **HTTP handlers** check permissions, parse requests and return responses. A simple lookup can stay here.
- **Models** own their data, queries and rules. A rule about one leg belongs on the leg; a sum across legs belongs with the collection.
- **Use cases** coordinate models and choose what must commit together. Handlers and workers call the same use case rather than repeating a decision.

## Ledger writes

- The use case chooses the lock; the database enforces it. Ledger writers for the same chain and network take the same lock **before** reading the balance. Take multiple locks in a consistent order.
- For a payment, check funds and record the transaction, its legs and its transaction index on **one connection, in one database transaction**. If any step fails, roll back all of them.
- Sign before that database transaction. Broadcast after it commits. Never hold the ledger lock across a node call.

See [Core concepts](concepts.md) for balance, payment and reorg rules.
