# Keep the context small

With each prompt the model gets the whole conversation again: your prompts, its answers, every file it has read and the output
of every command. That is the context. It only grows, and a full one is slow and makes a model worse, most of
all with a local model that has little room.

Much of it is of no use later: a small job on the side, a wrong way, the search for a bug that is fixed now. You can take
such parts out. **This is only about what the model reads. Your files stay as they are,** and git is the way to
bring those back.

## In short

| You want to | Type |
|---|---|
| Take out the last prompt and all that came of it | `/forget` |
| Take out the last three | `/forget -3` |
| Ask for something that need not be remembered | `/once PROMPT` |
| Do a job on the side with several prompts | `/mark`, the prompts, then `/forget` |
| Say something you asked before in another way | `/rewind`, and choose it from the list |
| Do several jobs from the same start | `/mark base`, then `/rewind base` before each new one |
| Undo any of these | `/back` |
| Make all that is old shorter | `/compact` |

You can use them in the terminal and [in an editor](#in-an-editor). They belong to yach's own agent: another one, such as goose, does
not have them.

## How full it is

`ctx 42%` in the status line says it, and a click on it shows the numbers. For the percentage yach has to know how much fits:
[`context` in the configuration](CONFIG.md#a-model).

Before it is full yach makes room by itself. It leaves out old output of tools, or lets the model write a summary of the
older part. `/compact` does that when you want it, and `/compact the error messages` says what matters most. A
summary costs time: a local server has to read the conversation again after it. To take a part out hardly
costs any, because the server still knows what was before it.

## Take something out: `/forget`

```
> /forget
Took out 1 prompt from »why does the parser test fail on Linux only?« on. About 24100 tokens before,
9300 now. /back undoes it.
```

- `/forget` goes back to an open `/mark`. If there is none it takes out the last prompt, with all that the
  agent did for it.
- `/forget -3` takes out the last three prompts, and `/forget NAME` all since that mark.
- It does not ask first, since `/back` undoes it. The answer always names the first prompt that went.
- You still see everything in the transcript. Only the model does not.

**The model keeps a short note,** so that it knows what has happened. yach writes it, which takes no time: your prompts in that
part (the last 12), the files that changed, whether commands ran, and the last answer, cut to about 1 KiB. A line in the
transcript has the note, a click unfolds it.

**To keep more than that,** say what matters after a colon. Then the model writes the note before the part goes:

```
/forget: which functions are slow, and the numbers
/forget -3: what we decided about the file format
/forget base: names of the new functions
```

If it does not write one, nothing goes.

## Only once: `/once`

```
/once which of these tests are slow?
/once /skill release-notes since the last tag
```

It is a prompt as any other, and when it is done it is taken out as with `/forget`. What you send while it works belongs to
it, and goes too. If it fails or you stop it, it stays, so that you can go on with it. yach then says how to take it
out.

For a question *while* the agent works there is `/btw`. That never gets into the conversation.

## A job on the side: `/mark`

```
/mark
why does the parser test fail on Linux only?
ok, fix it, and run the test again
/forget
```

The status line shows `mark +18k` as long as the mark is open: so much has come since. A click on it
types `/forget`, and Enter sends it.

**You forgot the mark?** `/forget -2` does the same for the last two prompts. Or set it later: `/mark -2` puts it before the
second last prompt.

`/forget -1` or `/rewind -1` in the middle of such a job does not close the mark.

## Several jobs from one start: marks with names

Let the agent read what all of the jobs need, and put a mark there:

```
read src/parser.rs and docs/GRAMMAR.md
/mark base
add the operator "**"
/rewind base
now better error messages
```

The second job starts with the two files read, and nothing of the first one but the names of the files that have changed.

- A mark with a name stays, so you can go back to it as often as you like. Set it again to move it.
- A name is one word and no number.
- `/forget base` leaves the note about the job, `/rewind base` does not. When you use `/forget base` again later, the
  note of yach about the job before goes too. What the model wrote for you after a colon stays.

## Go back: `/rewind`

`/rewind` shows a list: your marks with a name, and then your prompts, the last one first. Beside each prompt are its two
[numbers](#places).

```
Go back to before  type to search
  mark base  before: add the operator "**"
>   -1    3  now better error messages
    -2    2  add the operator "**"
    -3    1  read src/parser.rs and docs/GRAMMAR.md
```

Choose a prompt, and the conversation is as it was before it. The prompt is in the editor again: change it and send it, or
delete it. You can also type the place, `/rewind -2` or `/rewind base`, and then the editor stays empty.

It is as `/forget`, but the model only gets to know which files have changed and that commands ran, not what was said.

If the agent works, `/rewind` waits for the end of it. If you are typing something by then, or move in the transcript, the list does not open, and yach
says so.

## Undo: `/back`

`/back` goes to where the conversation was before the last `/forget`, `/once` or `/rewind`. A second `/back` goes forward again,
so it changes between the two. It does not go further back step by step: put a mark with a name where you may want to go again.
`/rewind NAME` also finds one in a part that was taken out, `/forget NAME` does not.

## Places

`/mark`, `/forget` and `/rewind` take a number instead of a name, and `/mark` also after one: `/mark base -2`. **A number
stands for the place before a prompt:**

| Number | Place |
|---|---|
| `-1` | before your last prompt |
| `-3` | before the third last, so `/forget -3` takes out three |
| `1` | before your first one: only the instructions are left, as in a new session |
| `4` | before the fourth: the first three stay |

Only prompts count that are in the context now. One that you sent while the agent worked counts too. `!command` and commands
such as `/mark` do not. The output of a `!command` goes with the prompt after it. A number that is not
there changes nothing, and yach says how many there are.

## What stays, whatever you take out

- **Files,** also those that the agent has changed. The model is told which, so that it reads them again. For
  commands and for tools of your own yach can only say that they ran.
- **Settings:** the mode, the model, the sandbox, what you allowed with "always", and projects from `/project add`.
- **What runs in the background.** The model still knows about it, and is told when it has ended.
- **The session.** Its file keeps everything. When you open it again the conversation is where you left it, with all marks.

## In an editor

With [`yach --acp`](ACP.md) all of this is there as commands of the agent. Two things are different: `/rewind` alone answers
with the places as text, and you type the one you want, such as `/rewind 3`. And the status line with the open mark is
missing.

How it is built, and why so: [REWIND.md](REWIND.md).
