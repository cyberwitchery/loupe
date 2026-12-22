# using loupe

```sh
loupe engagement.toml                 # a new session
loupe engagement.toml --resume        # go on with the last one, or name its log
loupe engagement.toml --coverage      # print what was examined, and end
```

loupe asks the terminal for its background when it starts and picks colors for light or dark. if it picks wrong, say
`--theme light` or `--theme dark`. a terminal that does not answer gets colors that can be read on both, and no grey
background behind your questions.

## the conversation

you ask, and the model reads, searches and runs commands until it has an answer. there is no limit on how long it may work,
and ctrl-c stops it at any time. the line above the input lights up when it is your turn. search covers hidden and ignored
files, because those often matter most, and it says so when it skips a file or stops early.

you see what a command prints while it runs. if you stop it, the model keeps what it printed until then.

when the model wants to use a tool that writes, the status line turns into a solid bar until you answer: ctrl-y allows the
call, and ctrl-n refuses it.

when an answer names a file of the target that the model did not open in this session, loupe says so below the answer. it
goes by the calls: `read`, hits of `search` and `grep`, and files that an `exec` command names or matches with a wildcard.
listing a file does not count as opening it, and neither does an mcp server’s word for what is in it. a command such as
`find | xargs cat` hides what it opens, and an answer may name a file just to say that it was not read, so loupe may name
a file too many.

when a conversation outgrows the model’s context, the model summarizes it, and goes on from the summary and its last
step. the transcript shows where this happened, and enter on that line shows the summary. the results of one step can
take up half of a prompt. calls beyond that are not run, and the model can make them again in the next step. the log
keeps everything, and a resumed session goes on from the same summary.

## going back

press tab to move from the input to the transcript, where you can select any part of it. from there you can open a file
that the text mentions, ask a question again in other words, or have the model go on from an earlier point. a rerun from a
tool result starts after the last call of that reply, so the model judges the same evidence anew.

editing and rerunning start a branch: a new session with its own log, which shares everything up to that point and notes
where it came from. the original stays as it is, and you can `--resume` either. what the model wrote to an mcp server after
that point is not undone, so loupe lists those calls in the branch.

`--resume` continues the session you used last in that engagement, or the one whose log you name. loupe rebuilds the
conversation from the log and keeps appending to it. you can switch to another model in between, but not to another target.
earlier tool results are not read again, so if the code has changed since, say so.

## reading

press ctrl-t to see the files of the target, and enter to open one. or press v on a file that an answer names. you read the
code with the model in the margin, which is at the side from 140 columns on, and below the code otherwise.

you mark what you have read with m, and nothing counts as read because it was on the screen. questions are about the
selected lines, and the answer stays beside them, also in later sessions.

a question in the margin is an aside. the model answers it knowing the conversation so far, but the conversation does not
learn of it and goes on in the meantime, and you can ask several at once. an aside has the same tools, apart from those
that write. how fast it is answered depends on whether your provider takes several requests at a time.

- c asks who calls the chosen name. it first shows every place that has the name, which is a search and not an analysis,
  and asks the model to tell the real callers apart if you press it again.
- b has the model try to break an assumption that the lines make, by running something in the container instead of giving
  an opinion on it.
- a asks anything else.

marks and notes are in `logs/<name>-reading.jsonl`. if a file changes, loupe finds a marked part again if it only moved, and
otherwise no longer counts it.

## coverage

the files each have two bars from their first line to their last: what the model was shown, and what you marked as read.
press y there to copy the report, or print it with `--coverage`.

the count covers all sessions of the engagement and comes from their logs. for the model it keeps apart the lines that it
read, those that a command printed, and those that it saw only as a search hit. a command does not say which files it
opens, so its output is matched by text: at least three lines in a row, or one that occurs nowhere else. some lines will be
missing, because loupe would rather count too little.

a line counts only while the file still says what was shown. lockfiles, vendored and generated files are listed on their
own, with the files that git ignores. that a line was shown to the model does not mean that the model understood it. the
model can ask for its own count too, and is told to do that before it says what it read.

## keys

anywhere in the conversation:

| key | does |
| --- | --- |
| tab | switch between input and transcript |
| ctrl-t | switch between the conversation and the files |
| ctrl-o | show or hide all thinking, tool output and long arguments |
| page up, page down, mouse wheel | scroll |
| click on a file name | open that file in `$VISUAL` or `$EDITOR`. names of files that exist in the target are grey in answers |
| drag with the mouse | copy that text, without the margin and with wrapped lines whole again |
| ctrl-r | search the questions you asked, and again for an older one |
| ctrl-y, ctrl-n | allow or refuse the call that loupe asks about |
| ctrl-c | stop the model |

in the input:

| key | does |
| --- | --- |
| enter | send |
| alt-enter, ctrl-j | new line |
| up, down | move between lines, then recall earlier questions |
| esc | cancel editing a question |
| ctrl-c on an empty prompt | quit |

in the transcript:

| key | does |
| --- | --- |
| up, down, or k, j | select the previous or next part |
| home, end, or g, G | select the first or last part |
| enter, space | show or hide this one, or switch an answer between rendered and source |
| y | copy this one; an answer as markdown |
| left, right, or h, l | choose among the files it mentions |
| v | read that file here |
| o | open that file in `$VISUAL` or `$EDITOR` |
| e | edit this question and ask it in a branch |
| r, then enter | rerun from here in a branch |
| esc | back to the input |

in the files and the code, ? shows all keys once a file is open, and ctrl-c stops the last question in the margin.

recalling and searching cover all sessions of the engagement, and only those. answers are rendered from markdown, which can
hide characters that matter (`&#34;` becomes a quote), so look at the source before you rely on one.

the terminal’s own way to select text still works if you hold its key for that, which is fn in terminal.app and option in
iterm2. it copies the screen as it is, margins included.
