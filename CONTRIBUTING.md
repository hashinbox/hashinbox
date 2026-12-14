# Contributing

Read this before you open an issue or a pull request. Hiring candidates: see also [HIRING.md](HIRING.md).

## Write it yourself

- Titles, descriptions, issues and commit messages are written by you, not by an AI.
- Keep it short: what changed and why, in a few sentences.
- No templates, headings, emoji, or lists that repeat the diff.
- AI can help you write code, but you must understand every line and be able to defend it.

## Start with an issue

- Not sure? Open an issue first: what is wrong, why, and what you propose.
- An issue names a real problem. "Improve reliability" is not one.

## One change, with a purpose

- One pull request does one thing. Split unrelated changes.
- It must add value: fix something real, remove code while keeping every feature, make a concept clearer, or open a new possibility.
- Not value on its own: formatting, renames, moving code around, wrappers, constructors or helpers nothing needs, abstractions for later.
- A performance claim needs numbers, before and after.

## Fit the codebase

- Follow the layers: packages/ is generic, sdk/ holds specific tools and no database, apps/ is the product.
- New code looks and behaves like the code around it.
- Less code is better, as long as every feature and the clarity stay.
- Do not rely on assumptions the code does not check.

## Hard no

- Hidden or obfuscated code, or generated code without its source.
- Changes to keys, secrets, auth or funds handling without a clear reason.
- Huge pull requests. Split them.

## How it is checked

- Every issue and pull request is reviewed automatically first: it can be labeled, commented on, or closed.
- If it was closed, fix what the comment says and open a new one.
