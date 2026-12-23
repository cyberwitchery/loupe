# changelog

## Unreleased

- let the engagement name docker networks for the model’s commands, with a note per network that goes to the model

## [0.1.0] - 2026-12-23

the first release.

- examine a codebase in a conversation with a model from ollama or anthropic, under the rules of an engagement file
- run the model’s commands in containers without network, and show their output while they run
- use tools from local mcp servers, with pinned and hidden parameters, and a question before each call that writes
- keep an append-only log of each session, resume it, and branch off from any earlier point
- summarize a conversation that outgrows the model’s context
- count which lines the model was shown and which the analyst marked as read, and print the rest as a report
- read the target with the model in the margin, with questions that do not interrupt the conversation
