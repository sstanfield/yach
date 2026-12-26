# Going back in the conversation: the design

**How to use it: [CONTEXT.md](CONTEXT.md).** This is how it is built, and why so.

Status, 2026-12-25: **all of it is built.** Tried with scripted servers and shortly with Qwen4, not in Zed.

All that is said stays in the context until yach makes room. Much of it is of no use later: a small job
on the side, a wrong way, the search for a bug that is fixed now. With the small context of a local model
that costs most. This is about taking such parts out without losing what they were good for.

## One idea for all of it

**The context goes back to what it was at an earlier place, and a note says what has happened since.**

A side quest, a prompt that leaves nothing behind, a rewind and a fork are all this. They differ only in the place
and in the note:

| Wish | Place | Note |
|---|---|---|
| Remove what was just done | before the last prompt | what it did |
| A prompt that is only for now | before it, when it is done | what it did |
| A side quest with several prompts | a mark that the user has set | what they did |
| Try another way from an earlier prompt | that prompt | only files that have changed |
| A fresh start, with the files that matter already read | a mark after reading them | only files that have changed |
| Back from there to where one was | the end of the part that was left | only files that have changed |

**Not a helper that gets the whole context.** The model would see the same, but yach would have to lead the prompts
of the user there and its questions back, and two would work in the same files. A helper is for work that goes on *beside* the main one.
`/btw` already is that, for questions.

## What stays true

- **Files do not go back, only the conversation.** So the note always names the files that have changed since. To
  bring files back is the work of git. Without the note the model would trust what it had read before.
- **Nothing is lost.** The file of the session only grows, and the transcript keeps all of it.
- **Only the user does it.** The model has no tool for it.
- What was allowed with "always", the mode, the model, the sandbox and added projects are settings of the user. They
  stay as they are now.

## Commands

| Command | What it does |
|---|---|
| `/mark [NAME] [NUMBER]` | Remember this place, or the one with this number if it was forgotten. Without a name it is the mark of a side quest, and the next one replaces it. |
| `/forget [NAME or NUMBER] [: WHAT MATTERS]` | Go back to there, and leave a note. With nothing after it: to the mark of the side quest, or if there is none, the same as `/forget -1`. |
| `/once PROMPT` | Do this, and forget it when it is done. |
| `/rewind [NAME or NUMBER]` | The same without the words of the note. With nothing after it: choose from a list of the marks and your prompts. One that is chosen there comes back into the editor, to change it. |
| `/back` | Undo the last of these: go to where the conversation was before it. Again: forward once more. |

**A number names a prompt, and the place is always the one before it:**

| Number | Place |
|---|---|
| `-1` | before the last prompt, so one goes |
| `-3` | before the third last, so three go |
| `1` | before the first: only the instructions and `AGENTS.md`, as in a new session |
| `4` | before the fourth: the first three stay |

- So nobody has to think of a mark first. `/forget -3` ends a side quest that was none at the start, and
  `/mark base -2` sets the mark that was forgotten.
- Only prompts that are in the context count, not those that were taken out. One that the agent got while it
  worked counts too, as the user sees it. `!command` and the commands of yach do not count.
  The output of a `!command` goes with the prompt after it.
- Prompts before a summary count too: one can go back over it.
- The list of `/rewind` shows both numbers beside each prompt, so that nobody has to count.
- **What it did is said each time:** "Took out 3 prompts from »why does the parser test …« on. /back undoes it."
  So a `3` instead of a `-3` is seen at once, and does no harm.
- A number that is not there, or `0`, changes nothing and says how many there are. A mark cannot have a number as its name.
- **`/back` goes from one to the other and back.** It undoes the last `/forget`, `/once` or `/rewind`, not one after the
  other: for places before that there are marks. What was said after it is taken out, and there again with the next `/back`.
- **An open mark of a side quest stays when only a part of it goes,** with `/forget -1` or `/rewind -1` to say a prompt in another way.
  Only going back to the mark itself, or to before it, closes it.
- `/forget` needs a place in the conversation as it is now. For a mark in a part that was taken out there is `/rewind`.

A side quest:

```
/mark
why does the parser test fail on Linux only?
ok, fix it, and run the test again
/forget
```

A base for several small jobs, for a small context:

```
read src/parser.rs and docs/GRAMMAR.md
/mark base
add the operator "**"            (work, more prompts)
/rewind base                     (the next job, with only the two files read)
/back                            (or on with the first one)
```

- A mark with a name can also be set again somewhere else, and stays after `/forget` and `/rewind`, so it can be used again and again. Marks belong to
  the session and are there after it was opened again.
- While the agent works these commands wait as a prompt does.
- `/once /skill NAME` works too. A prompt that comes while it works belongs to it, and goes with it.
- **If `/once` fails or is stopped it is not forgotten.** The user may want to go on with it, or take it out: yach says with
  which number, since `/forget` alone would go to an open mark.
- The list of `/rewind` is not shown when the user types something, moves in the transcript or is in a `/btw` by then, and it closes when the agent
  goes on to work: its numbers would not be right any more.
- In the editor over ACP (`yach --acp`) they are commands of the agent, as `/compact` is. `/rewind` without a name
  lists the places there. An agent that yach only drives does not have them.

## The note

What yach knows for sure, without a request to the model:

```
[yach: the user has taken a part of the conversation out, you do not see it any more. It is done, so do
not go on with it. The user asked in it:
- why does the parser test fail on Linux only?
- ok, fix it, and run the test again
 Files changed in it, and they stay so: src/parser.rs, tests/parser.rs. Read them again before you rely on
what you know of them. 11 commands ran, they may have changed more.
Your last answer in it: The test compared paths with ... It passes now.]
```

- The answer is cut to about 1 KiB. It mostly is a good summary already, and it costs nothing.
- **`/forget NAME: WHAT MATTERS`**, also with a number or only the colon, asks the model for the note, before the part goes. That is one short answer: the
  server knows all of what it is about. The list of files stays the one of yach. If it fails, nothing goes.
- When the same mark is used again, the note of the time before goes with that part. What the model wrote with `/forget NAME: WHAT MATTERS` is
  taken over into the new note, up to 4 KiB of it. After `/rewind` it is not.
- After `/rewind` and `/back` there is no answer and no prompt in it, only files and commands. If nothing has
  changed, there is no note.
- It also has what still runs in the background. A job or a helper that was started before the place and has ended since is said
  after it, with the answer of the helper: the model would wait for it. Added projects are said there too. That the shell is off or that a plan is wanted is said
  again if the model does not know it there.
- At most the last 12 prompts are in it, each with at most 300 bytes.
- Files that a helper brought in count, and those that `write` and `edit` changed. For `!command` and the shell yach
  can only say that they ran, and the same for tools of the configuration and of MCP servers, with their names. Only those
  with a `kind` that reads (`read`, `search`, `fetch`) are left out, and what the user did not allow. Where git is there, a look at `git status` before and after can name more: later, if it is missed.

## How it is built

- **One new entry in the file of the session:** `back`, with the place and the note. The place is the number of a
  line in the file, so it also works for one that is itself after a `back`. `mark` is the second one, with a name.
- **The context is a function of the entries.** To go back, replay those that lead to the place. No second copy of
  the context has to be kept, and to open a session does the same as the live one.
- **It goes back over a summary too.** If the side quest was so long that yach made room in it, the old
  context is there again as it was. That is better than any summary of it.
- `Seen` is emptied, as after a summary: to replace a file it has to be read again. The steps of the plan, and what the
  model was told of modes and directories, come from the replay.
- An older yach does not know the entry and leaves it out. It would show the model all of it: no harm, only longer.
- **The transcript** gets a line that says what was taken out, with the note in it, as for a summary. The part itself
  stays as it was. To fold it, or to draw it in grey, would need a way to say so to the interface: only if it is missed.
- **The status line** shows an open mark and what has come since, `mark +18k`. A click types `/forget`. Otherwise it is
  forgotten that a side quest is open.

## What it costs

Measured on 2026-12-25 with oMLX and Qwen4, one run with small sizes:

| Request | Tokens | From the cache | Time |
|---|---|---|---|
| The side quest, 3,000 tokens | 11,939 | 8,948 | 9.7 s |
| After `/forget`, with a note | 8,984 | 8,948 | 2.7 s |
| `/rewind 1`, and 2,000 new tokens | 4,970 | 0 | 18.8 s |
| `/back` to where it was | 9,003 | 8,980 | 1.2 s |

- The start stays the same, so going back is nearly free. A summary changes the start and all after it is read again.
- **This server only finds places where a request has ended.** The start alone is none, so a rewind to there
  (`1`) reads the instructions again, some seconds for a few thousand tokens. The places after it are found.
- Other servers can be worse at `/back`: one that keeps only the last conversation reads all of it again. Not measured.

## Steps

1. **`/mark`, `/forget` and `/back`**, with names and numbers, the note of yach, the two entries, opening again. **Done**, also
   tried with Qwen4: it knew from the note what was done, and looked at the file again.
2. **`/once`**, and the mark in the status line. **Done.**
3. **`/rewind`** with the list. **Done.** The backend sends the places as an event, and who has no lists shows them as text.
4. **The note by the model**, `/forget NAME: WHAT MATTERS`. **Done**, also tried with Qwen4.

Each is of use alone. Checks for all of them:

- The request after going back starts with the same bytes as the one at that place.
- A session that is opened again sends the same as the one that went on.
- Going back over a summary, over results that were left out, and over images.
- With a helper or a command still running in the background: its news comes later, and the model can understand it.
- A file changed in the part that is gone is not replaced without a new look at it.
- Numbers after a part was taken out, after `/back`, over a summary, and with prompts sent while the agent worked.
- `/back` after `/forget`, twice, and after more prompts.
- A crash between the part and the `back` entry leaves the session as it was before.
- After a change to a model with a smaller window the place may not fit: room is made as usual.

## Decided on 2026-12-25

1. The names are as above.
2. yach writes the note. The model does it only when asked, with `/forget NAME: WHAT MATTERS`.
3. `/forget` does not ask first, since `/back` undoes it.
4. Files never go back: this is about the context.
5. Places have numbers too, from the end and from the start.
