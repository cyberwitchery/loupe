# what loupe protects, and what it does not

the code you examine is confidential, and it may be hostile. loupe limits where it can go and what it can do. this page
says how, and where that ends.

## where the target’s content goes

- **to the model’s host**, which has to be in `allowed_hosts`. loupe follows no redirects and uses no proxy.
- **to the log.** every session writes an append-only log to `logs/` next to the engagement file. it holds each request
  exactly as it was sent, each reply and each tool result, so you can trace a claim back to what the model had read. the
  log contains the target’s code in plain text (readable only by you), so treat it like the target itself.
- **to mcp servers**, if the model passes it to one of their tools. `allowed_hosts` does not apply to them.
- **to the docker networks you name for commands.** a command can send the target’s code to whatever it reaches there,
  and loupe does not ask you first. `allowed_hosts` does not apply to commands. what comes back is a tool result like
  any other, so it reaches the model’s host and the log.

## what the model can do

- `read`, `search` and `coverage` are always there. they stay inside the target, also when a link in it points elsewhere,
  and they neither write nor run anything.
- `exec` runs commands in a container with no privileges, limited memory and processes, docker’s filter for system
  calls, and the target mounted read-only. it has no network unless the engagement names docker networks for it, and the
  note you write for each network goes to the model. nothing of your environment or your docker settings gets in, since
  docker would otherwise pass on the proxies you set there. loupe refuses to use a remote docker daemon.
- tools of mcp servers are limited by what the engagement file offers, pins and hides. loupe asks you before each call of
  a tool that the server does not mark as read-only, and shows all that the model wants to pass to it. it does not ask
  about tools that only read, or those you `trust`.

## what loupe does not protect against

- **mcp servers run as you**, outside the container and with your network. pins, hidden parameters and questions control
  what the model can ask of them, not what they do on their own. whether a tool only reads is the server’s own word.
- **the target can lie to the model.** text in the code can steer what the model looks at and what it says. the container
  and the questions limit what a steered model can do, but its answers are still yours to check.
- **the model’s host sees what the model sees.** `allowed_hosts` decides which host that is, not what it keeps.
- **a container is not a separate machine.** it shares the kernel of its host. on macos that is the kernel of docker’s
  virtual machine, which all your containers share. if you expect the target to attack it, set `runtime` in the `[exec]`
  section to one that docker has and that puts more in between, such as gvisor’s `runsc`. we have not tested loupe with
  gvisor.
- **a network that is not internal lets commands out.** they can then reach the internet, services on your own machine
  (with docker desktop also those that listen only on localhost), and possibly your local network. loupe tells the model
  so, but does not limit where a command goes. an internal network can still reach the machine docker runs on, unless
  you create it as [the engagement file](engagement.md#commands) describes.
