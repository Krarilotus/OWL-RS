# What a candidate answers differently from the last release

One fleet job asks the last release and a candidate the same questions over HTTP and lists every answer that differs.
It runs once for each release candidate, before anything is timed. A lost row, a weaker word, a larger explanation or a
new refusal stops the candidate unless [known.toml](known.toml) has it with its reason.

    export FLEET_OWNER=t3:<your own thread>
    bash benches/release-diff/run.sh [CANDIDATE [RELEASE [INPUT,INPUT...]]]    # prints the job's name
    fleet results JOB                                                         # report.txt, differences.tsv, answers.jsonl.gz

By default the candidate is this checkout's HEAD, and the release is the one [night.toml](../count/night.toml) names.
Another release, such as one whose commits aren't on this line, is the second argument. The job is shareable: 4 cores,
8 GB, any Linux host the private overlay lists.

| End | Means |
|---|---|
| 0 | alike, or every difference is listed |
| 1 | a difference without an entry, or an entry whose difference is gone |
| 75 | no verdict: a build or a server failed, other questions were asked than `known.toml` says, too few had rows, the last release disagreed with itself too often, or a control wasn't found |

## What is asked

| Input | Data | Settings | Questions |
|---|---|---|---|
| `plain/dump`, `union/dump`, `owl2-rl/dump`, `owl2-ql/dump` | the random data sets of the differential tests ([the dump](../oracle/README.md)); under `union` in two named graphs; under a regime with a few schema statements | reasoning off, off with the union default graph, `owl2-rl`, `owl2-ql` | the tests' random queries |
| `plain/service` | the same | reasoning off | each query through `SERVICE` to the server itself, held against its own direct answer |
| `MODE/grid` | every datatype in up to eight small stores: named, with a value, with an impossible one, beside a class hierarchy | `owl2-dl`, `owl2-rl`, `owl2-ql` | reads, the store's consistency; under `owl2-dl` also `/classification` and `/realisation`; `/explain` in the hierarchy stores |
| `MODE/w3c` | the W3C OWL 2 test cases' ontologies, as published, without their imports | the same | every statement, and up to 12 names of each as a class and as a property |
| `MODE/random` | 300 random ontologies, by the generator and sizes of the DL oracle check | the same | two to four random patterns each |

The candidate's checkout makes the cases, once for both sides. Whether a server takes the data is a question like the others.

## What counts as a difference

- **Each release runs twice, side by side.** A question the *last release* answers in two ways is left out and counted; above
  the limit in `known.toml` there is no verdict. A candidate that answers in two ways differs.
- **LESS:** fewer rows, a weaker word (`complete`, `sound-only`, `unsound`), a refusal or an ended server where there was an
  answer, an explanation that names more statements. **MORE** is the reverse, **OTHER** neither, such as as many but other
  rows. All three need an entry.
- **Not compared:** the texts of errors and reasons, the order of rows where the query doesn't fix it, which statements an
  explanation of the same size names, and which blank node stands in a cell.

## The list

An entry in [known.toml](known.toml) has the sentence a user reads, a ground and its cases. The ground is a W3C address or words
that stand in the *last release's* docs, looked up there: a change can't bring its own ground along. A case is a question with
this tree's exact new answer, so a second change to it shows again. Many alike may stand as one group, with their number and a
checksum over every question and new answer, but only where the rows are the same and one word took another's place. An entry no
question shows any more fails. After a release the entries go, and `[input]` and the controls are brought up to date.

The controls are known differences the run has to find, each against the releases that show it; against any other release
the same question counts like the rest. One is planted: the candidate
is asked another question, so a row lost behind `SERVICE` is there to find whatever the release.

## What it can't see

The library's own entailment questions, a `/classification` stopped early, `/explain` beyond the hierarchy stores, speed, logs, SHACL,
access rules, updates, stores on disk and upgrades. The W3C SPARQL cases aren't asked: they have their own suite. Nine W3C
ontologies are left out by name in [cases.py](cases.py), because the last release's server ended or stayed silent on them. A fault
both releases have doesn't show.

## What the design rests on

*Randomized Differential Testing of RDF Stores* (Yang et al., 2023) gives several stores the same graph and random queries;
*Vive la Différence: Practical Diff Testing of Stateful Applications* (Zhu et al., 2025) asks an old and a new version the same and
shows the developer each difference. How answers are compared follows our note *When answers count as the same*; that the run
counts what was compared, not what was generated, follows *Measuring what a test generator reaches*.
