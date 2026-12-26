# What a candidate answers differently from the last release

One fleet job asks the last release and a candidate the same questions over HTTP and lists every answer that differs.
It runs once for each release candidate, before anything is timed. A lost row, a weaker word, a larger explanation or a
new refusal stops the candidate unless [known.toml](known.toml) has it with its reason.

    export FLEET_OWNER=t3:<your own thread>
    bash benches/release-diff/run.sh [CANDIDATE [RELEASE [INPUT,INPUT...]]]    # prints the job's name
    fleet results JOB                                                         # report.txt, differences.tsv, answers.jsonl.gz

By default the candidate is this checkout's HEAD, and the release is the one [night.toml](../count/night.toml) names.
Another release, such as one whose commits aren't on this line, is the second argument. The job is shareable: 4 cores,
12 GB, any Linux host the private overlay lists.

| End | Means |
|---|---|
| 0 | alike, or every difference is listed |
| 1 | a difference without an entry, or an entry or a control whose difference is gone; this comes before 75 |
| 75 | no verdict: a build or the last release's server failed, other questions were asked than `known.toml` says, too few had rows, the last release disagreed with itself or neither release answered too often, or the planted loss wasn't found |

## What is asked

| Input | Data | Settings | Questions |
|---|---|---|---|
| `plain/dump`, `union/dump`, `owl2-rl/dump`, `owl2-ql/dump` | the random data sets of the differential tests ([the dump](../oracle/README.md)); under `union` in two named graphs; under a regime with a few schema statements | reasoning off, off with the union default graph, `owl2-rl`, `owl2-ql` | the tests' random queries |
| `plain/service` | the same | reasoning off | each query through `SERVICE` to the server itself, held against its own direct answer |
| `MODE/grid` | every datatype in up to eight small stores: named, with a value, with an impossible one, beside a class hierarchy | `owl2-dl`, `owl2-rl`, `owl2-ql` | reads, the store's consistency; under `owl2-dl` also `/classification` and `/realisation`; `/explain` in the hierarchy stores |
| `MODE/w3c` | the W3C OWL 2 test cases' ontologies, as published, without their imports | the same | every statement, and up to 12 names of each as a class and as a property |
| `MODE/random` | 300 random ontologies, by the generator and sizes of the DL oracle check | the same | two to four random patterns each |

The checkout that starts the job makes the cases, once for both sides. Whether a server takes the data is a question like the others.

## What counts as a difference

- **Each release runs twice, side by side.** Where the *last release* answers in two ways and the candidate says one of the two,
  the question is left out and counted; above the limit in `known.toml` there is no verdict. A candidate that says anything
  else, answers in two ways itself, or never answers what the last release answered once, differs.
- **LESS:** fewer rows, a weaker word (`complete`, `sound-only`, `unsound`), a refusal, an unreadable answer or an ended server
  where there was an answer, fewer explanations or one that names more statements. **MORE** is the reverse, **OTHER** neither, such
  as as many but other rows. All three need an entry.
- **A server that ends right after an answer has ended on it,** or on the next question if it takes a moment. Where that is
  the next store, the store is loaded and asked all the same. A candidate that can't start, or ended or hung 20 times, isn't
  started again: every later store says "the server ended".
- **What was late on some of the four servers is asked there once more,** since they share a host. Late again is late.
- **Not compared:** the texts of errors and reasons, the order of rows where the query doesn't fix it, which statements an
  explanation of the same size names, whether it is verified and minimal, and a blank node beyond its own row. Questions neither
  release answered are named and counted, up to a limit in `known.toml`.

## The list

An entry in [known.toml](known.toml) has the sentence a user reads, a ground and its cases. The ground is a page of the W3C's or a
passage of the *last release's* docs, looked up there: a change can't bring its own ground along. A case is a question with this
tree's exact new answer, so a second change to it shows again. An entry no question shows any more fails. After a release the
entries go, and `[input]` and the controls are brought up to date.

Many alike may stand as one group, with their number and a checksum over every question and new answer: one word of completeness
or consistency for another over the same rows (never `consistent` for `inconsistent`), or the same number of new rows under the
same words, with none gone. A lost row, a refusal, an ended server and a lost or larger explanation are listed one by one.

The controls are known differences with the candidate's exact answer, each against the releases that show it; one that is gone
fails like an entry. Against any other release the same question counts like the rest. One is planted: the candidate is asked
another question, so a row lost behind `SERVICE` is there to find whatever the release. Without it there is no verdict.

## What it can't see

The library's own entailment questions, a `/classification` stopped early, `/explain` beyond the hierarchy stores, speed, logs, SHACL,
access rules, updates, stores on disk and upgrades. The W3C SPARQL cases aren't asked: they have their own suite. Ten W3C
ontologies are left out by name in [cases.py](cases.py): the last release's server ended or stayed silent on nine of them, and one
passes the run's memory cap of 3 GiB a server. A fault both releases have doesn't show. Some stores ask little: 131 of the 456 W3C ontologies have no name to ask about, only every
statement and their state, and under `owl2-dl` both releases refuse 110 of them and 43 of the random ones.

## What the design rests on

*Randomized Differential Testing of RDF Stores* (Yang et al., 2023) gives several stores the same graph and random queries;
*Vive la Différence: Practical Diff Testing of Stateful Applications* (Zhu et al., 2025) asks an old and a new version the same and
shows the developer each difference. How answers are compared follows our note *When answers count as the same*; that the run
counts what was compared, not what was generated, follows *Measuring what a test generator reaches*.
