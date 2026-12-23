# loupe

loupe is a terminal harness for due-diligence and security work. a language model examines a codebase with you, and you
decide where the code may be sent, what the model may do, and what counts as read.

general coding agents are made to change code, and they leave little behind that you could put in a report. if you
examine code that belongs to someone else, you have other questions: may this model’s host see the code at all? what did
the model look at before it said that? what has nobody looked at yet? loupe is built around those. each engagement has a
file with its rules, every session leaves a log that holds what was sent and what came back, and loupe counts which lines
were examined, so that “not examined” can be a section of your report and not a guess.

we build loupe for our own engagements, so we may turn down features that do not fit them.

## installation

you need rust 1.95 and a model, either from an [ollama](https://ollama.com) you run or from anthropic’s api. loupe runs
on macos and linux. docker is only needed if the model should run commands.

```sh
git clone https://github.com/cyberwitchery/loupe && cd loupe
cargo install --locked --path .
```

## usage

an engagement starts with a file. it names the code to examine, the model, and the hosts that may receive the code. keep
it outside the target, because the logs go next to it:

```toml
name = "loupe"
target = "loupe/src"
allowed_hosts = ["localhost"]

[model]
provider = "ollama"
url = "http://localhost:11434"
name = "qwen4"
context = 65536
```

loupe refuses to start if the model’s host is not on the list. [example.toml](example.toml) has all settings.

```sh
loupe engagement.toml
```

this opens a conversation. we pointed loupe at its own source and asked whether the target’s content can reach a host
that is not in `allowed_hosts`. qwen4 searched and read for a minute and a half, and then said, among other things:

> **Mostly no, by design — with one gap: MCP tools are never checked against `allowed_hosts`.**
>
> 1. **Model provider (the main egress) — enforced.** The engagement loader rejects startup unless `model.url`'s host is
>    in `allowed_hosts` (engagement.rs:136-139, tested at engagement.rs:186-189).

that is right, and [what loupe protects](docs/security.md) says so too. the places it cites can be opened from the
conversation, to check them or to read on. `loupe engagement.toml --coverage` then prints what the answer rests on:

```
| | lines |
| --- | --- |
| read by the analyst | 0 (0%) |
| shown to the model by reading the file | 918 (10%) |
| shown to the model only in the output of a command | 0 (0%) |
| shown to the model only as a search hit or in part | 220 (2%) |
| not examined | 8054 (89%) |
```

the report goes on with the lines of each file that nobody has examined.

from there you can

- press ctrl-t to see the files with what was examined, and read the code with the model in the margin. what you ask
  there does not interrupt the conversation.
- go back to any earlier question and branch off from it, while the original session stays as it is.
- come back later with `--resume`.
- let the model run commands in a container, to build the code and try out what it suspects. it has no network, unless you
  name docker networks for it.
- give the model tools from your own mcp servers, for instance to read what your scanners found.

## documentation

- [the engagement file](docs/engagement.md): models, commands, images and mcp servers
- [using loupe](docs/usage.md): the conversation, reading, coverage, sessions and keys
- [what loupe protects](docs/security.md), and what it does not
- [contributing](CONTRIBUTING.md)

## license

[apache 2.0](LICENSE)
