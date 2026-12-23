# the engagement file

every engagement has a toml file that says what is examined, by which model, and where the target’s content may be sent.
[example.toml](../example.toml) has every setting with a comment. this page explains the choices behind them.

`name` is part of the names of the logs, which go to `logs/` next to the file. `target` is the directory to examine,
relative to the file. the file has to be outside the target, since the target could otherwise bring its own rules, and
the model could read the logs. a setting that loupe does not know is an error, so that a typo cannot loosen a rule.

`allowed_hosts` names the hosts that may receive the target’s content. loupe refuses to start if the model’s host is not
one of them, and it follows no redirects and uses no proxy, because either could carry the content somewhere else.

## models

`provider` in the `[model]` section is `ollama` or `anthropic`. `context` is the model’s context window in tokens, for the
prompt and the answer together.

for anthropic, loupe reads the api key from the environment variable that `key_env` names (`ANTHROPIC_API_KEY` if you
leave it out), so the key is never in the engagement file. it is not in the log or passed to mcp servers either. target
content then leaves your machine, so check that the engagement allows it before you add the host to `allowed_hosts`.

the api charges for the whole conversation on every step, so loupe asks it to cache what it has already seen. the log
notes how many tokens of each request came from that cache.

a session stops when it has used `session_tokens`. for anthropic that is a million unless you set it, and for ollama there
is no limit unless you do. cached tokens count a tenth, and going back or resuming does not reset the count. loupe checks
before each request, so the last one can go over, and requests that fail or that you stop are not counted. a limit on the
key itself is still worth having.

anthropic’s models can decline security questions. loupe shows the category as an error and does not switch to another
model by itself. thinking from anthropic is only valid in the conversation it came from. when a summary replaces the
conversation, or a session is resumed with other tools, the model loses it and loupe says so.

## commands

if the file has an `[exec]` section, the model can run shell commands with `exec`, without asking you first. each command
gets a new container from the image you name, with the target mounted read-only at `/target`. it has no network unless
`networks` names docker networks for it. only `/tmp` is writable. it lasts until loupe ends, so the model can build once
and go on from there. a command may run for `timeout` seconds, which is ten minutes if you leave it out.

loupe never pulls images, so build one first. the [Dockerfile](../Dockerfile) has common tools for reading code, such as
git, ripgrep, jq and python:

```sh
docker build -t loupe - < Dockerfile
```

since commands have no network by default, a project’s tests only run if the image also has its toolchain and
dependencies. for a rust project, [rust.Dockerfile](../rust.Dockerfile) adds the crates from its lock file, so the model
can build it, run its tests and try out what it suspects:

```sh
docker build -t loupe-rust --build-arg BASE=rust:1-slim-trixie - < Dockerfile
docker build -t loupe-myproject -f rust.Dockerfile ../myproject
```

`runtime` sets a docker runtime other than the default. [what loupe protects](security.md) says when you want one.

`networks` names the docker networks the container joins, so the model can reach what runs on them by container name or
alias. the note you write for each network goes into the tool description, so the model knows what is there without
probing for it. loupe does not create networks, the same way it does not pull images. for a playground that stays in the
local environment, create an internal one:

```sh
docker network create --internal \
  -o com.docker.network.bridge.gateway_mode_ipv4=isolated playground
```

`--internal` leaves out the route to the internet. the option after it also keeps commands from the services of the
machine that docker runs on, which they could otherwise reach at the network’s bridge address. a network without
`--internal` leads to the internet, to your own machine and possibly to your local network, and loupe tells the model
so. docker’s own networks, `host`, `bridge` and `none`, are refused.

you can recreate a network while loupe runs. if it is then no longer internal, or has become so, commands fail until you
restart loupe, since the model was told otherwise.

## mcp servers

loupe can use tools from local mcp servers, so the model can read what your scanners found or record findings of its own.
give each server an `[mcp.<name>]` section with its command.

a server may hold other engagements too, so use `pin` to set the parameter that names the engagement. the model cannot
change it. by default the model then gets the tools that the server marks as read-only and that the pin applies to.
everything else has to be named in the server’s section, where you can set:

- `also` adds tools, such as those that write. it can also add tools without the pinned parameter, which may then reach
  other engagements.
- `only` replaces the default with an exact list. use it for a server whose read-only marks you do not trust, or if the
  tools take up too much context. loupe refuses to start if they would fill more than half of a prompt.
- `trust` names tools that may write without asking you, for those you would always allow.
- `hide` removes a parameter that reaches too far, such as a path to any file on your disk.

when loupe starts, it shows how many tools each server offers, and which of them can write or are not pinned.
