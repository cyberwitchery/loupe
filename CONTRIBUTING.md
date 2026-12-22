# contributing

we build loupe for our own engagements, so open an issue before you put work into a feature. fixes are welcome.

before you send a change, run:

```sh
scripts/ci.sh
```

it runs the checks of ci: formatting, clippy, the tests, the minimum rust version, the docs build, `cargo deny`,
coverage, and on linux the unsafe budget. it tells you which tools to install if one is missing. the tests of the
sandbox need a local docker with `alpine:3`; `cargo test` alone leaves them out.

## how the code is laid out

| where | what |
| --- | --- |
| `src/agent.rs` | the loop: ask the model, run its calls, repeat. also asides, branches and summaries |
| `src/provider.rs`, `src/ollama.rs`, `src/anthropic.rs` | requests to the model, and its replies |
| `src/tools.rs`, `src/sandbox.rs`, `src/mcp.rs` | what the model can call: reading and searching, commands, mcp servers |
| `src/engagement.rs` | the engagement file |
| `src/log.rs`, `src/resume.rs` | the log, and rebuilding a session from it |
| `src/coverage.rs`, `src/reading.rs`, `src/cite.rs` | what was examined, the analyst’s marks and notes, files that a text names |
| `src/tui.rs`, `src/tui/reader.rs`, `src/text.rs`, `src/theme.rs` | the interface |
| `src/loop_tests.rs` | tests of the whole loop against a scripted server |

## things to keep in mind

- **the target is hostile.** its text reaches the terminal, the model and the log, so what is drawn goes through
  `text::clean`, and paths go through `tools::resolve`.
- **the log is enough.** whatever changes the conversation is written to the log first, and `resume.rs` has to rebuild the
  same conversation from it.
- **every call gets a result**, also when it is stopped or refused, because providers reject a conversation without them.
- **say what was left out.** a result that is cut off, a file that is skipped or a count that may be too low says so.

if a change adds or changes something a user can see, update the page under [docs/](docs/) in the same change. output in the
docs comes from a real run. keep documentation lowercase.
