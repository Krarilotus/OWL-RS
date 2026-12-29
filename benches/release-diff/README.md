# Does a head lose anything against the last release?

One command asks whether a head answers what the last release answers, as completely, and for as little work. It sends two
fleet jobs and makes one page of them: **the answers,** the same questions to both over HTTP, and **the count** of the
instructions each takes for the catalogue's cases ([count](../count/README.md)).

    export FLEET_OWNER=t3:<your own thread>
    bash benches/release-diff/run.sh [HEAD [RELEASE [INPUT,INPUT...]]]    # sends both jobs, prints the set's name
    bash benches/release-diff/run.sh report SET [LINE...] [--cut]         # the page, once both have ended

By default the head is this checkout's, and the release is the one [night.toml](../count/night.toml) names. The answers are
asked whole, or by the inputs named. Counted are the rows of the crates that the head changes on the line, or all rows where
the head is on it or changes a dependency (a new version number is one), a build setting or the compiler. Another compiler or release
profile than the release's gives no count, only the answers: the two sides would differ by more than their code. Both jobs are shareable, on any Linux host for tests.
A head that changes nothing on the line that the product is built from sends no job: the command says so, prints no name, and
ends with 0, which then means "nothing to compare" and not "nothing lost".

## One page

| Word | Means |
|---|---|
| LESS | fewer rows, a weaker word, or another answer; a counted row that has no count on the head alone |
| REFUSED | an error where there was an answer, or a memory limit that no longer suffices |
| SLOWER | a counted row beyond its bound. The count flags it; how much time it is, only a clock says |
| MORE, accepted, not known | printed, and fail nobody: a row won, a difference that `known.toml` or a row's own bound accepts; a row whose equal runs lie too far apart, that has no count on the release, that took another route than its own, or that only a time can judge |
| NOT ASKED | the kinds that neither part asks, by name, the inputs left out, and the head's crates that no counted row runs |

**Two lists: "new with this head" and "the line has it already".** The second comes from LINE, the line's newest results: an answers
job's `differences.tsv` and a count's JSON (`night.sh report JOB --json`). The page says which commit each is of; one against another
release excuses nothing. The command ends with 1 for a loss in the first list, with `--cut`, for a release, for one in either; else
with 75 where a part has no verdict or an entry of `known.toml` no longer holds, else with 0. A counted row that the line has lost too
is the head's own again where it stands above the line's figure by more than its bound, both spreads taken off.

## The answers alone

A lost row, a weaker word, a larger explanation or a new refusal is a loss unless [known.toml](known.toml) has it with its
reason. `fleet results SET-answers` has its report.txt, differences.tsv and answers.jsonl.gz.

| End | Means |
|---|---|
| 0 | alike, or every loss is listed; what the candidate answers more is printed |
| 1 | a loss or another answer without an entry, or an entry or a control whose difference is gone; this comes before 75 |
| 75 | no verdict: a build or the last release's server failed, other questions were asked than `known.toml` says, too few had rows, the last release disagreed with itself or neither release answered too often, or the planted loss wasn't found |

## What is asked

| Input | Data | Settings | Questions |
|---|---|---|---|
| `plain/dump`, `union/dump`, `owl2-rl/dump`, `owl2-ql/dump` | the random data sets of the differential tests ([the dump](../oracle/README.md)); under `union` in two named graphs; under a regime with a few schema statements | reasoning off, off with the union default graph, `owl2-rl`, `owl2-ql` | the tests' random queries |
| `plain/service` | the same | reasoning off | each query through `SERVICE` to the server itself, held against its own direct answer; its word is compared too |
| `MODE/witness`, `MODE/witness-since-RELEASE` | a small store each, in `known.toml` | reasoning off, or any regime | single questions beside the drawn ones: what a `write` answers, then a `query`, then the store's `consistency`. Those of a repair say `since` which release has it, and aren't held against an earlier one |
| `plain/replayed`, `owl2-rl/replayed` | the same by writes: some loaded, the rest inserted, other statements put in and taken out again; no `owl:inverseOf`, as OWL 2 has none for literals | reasoning off, `owl2-rl` | the same, also held against the same data loaded at once |
| `plain/shipped` | the same as `plain/dump` | as shipped, in memory: only the port, the folder and the reasoning are given beside that | the same |
| `MODE/grid` | every datatype in up to eight small stores: named, with a value, with an impossible one, beside a class hierarchy | `owl2-dl`, `owl2-rl`, `owl2-ql` | reads, the store's consistency; under `owl2-dl` also `/classification` and `/realisation`; `/explain` in the hierarchy stores |
| `MODE/w3c` | the W3C OWL 2 test cases' ontologies, as published, without their imports | the same | every statement, and up to 12 names of each as a class and as a property |
| `MODE/random` | 300 random ontologies, by the generator and sizes of the DL oracle check | the same | two to four random patterns each |

The checkout that starts the job makes the cases, once for both sides. Whether a server takes the data is a question like the others.

## What counts as a difference

- **Each release runs twice, side by side.** Where the *last release* answers in two ways and the candidate says one of the two,
  the question is left out and counted; above the limit in `known.toml` there is no verdict. A candidate that says anything
  else, answers in two ways itself, or never answers what the last release answered once, differs.
- **LESS:** fewer rows, a weaker word (`complete`, `sound-only`, `unsound`), a refusal, an unreadable answer or an ended server
  where there was an answer, fewer explanations or one that names more statements. **MORE** is the reverse, but a row
  more only where the last release's answer says that some may be missing (`sound-only`) or was none: any other answer it contradicts,
  and one of the two is wrong. **OTHER** is that, or as many but other rows. LESS and OTHER need an entry.
- **A server that ends right after an answer has ended on it,** or on the next question if it takes a moment. Where that is
  the next store, the store is loaded and asked all the same. A candidate that can't start, or ended or hung 20 times, isn't
  started again: every later store says "the server ended".
- **What was late on some of the four servers is asked there once more,** since they share a host. Late again is late. A case with a
  write is asked again whole, and only the second try counts: the report names it.
- **Not compared:** the texts of errors and reasons, the order of rows where the query doesn't fix it, which statements an
  explanation of the same size names, whether it is verified and minimal, and a blank node beyond its own row. Questions neither
  release answered are named and counted, up to a limit in `known.toml`.

## The list

An entry in [known.toml](known.toml) has the sentence a user reads, a ground and its cases. The ground is a page of the W3C's or a
passage of the *last release's* docs, looked up there: a change can't bring its own ground along. A case is a question with this
tree's exact new answer, so a second change to it shows again. An entry no question shows any more fails. After a release the
entries go, and `[input]` and the controls are brought up to date. Each answer the release repaired leaves one question
among the witnesses, with its small store: the drawn questions seldom meet such data, and a later head could lose it unseen.

Many alike may stand as one group, with their number and a checksum over every question and new answer: one word of completeness
or consistency for another over the same rows (never `consistent` for `inconsistent`), or the same number of new rows under the
same words, with none gone. A lost row, a refusal, an ended server and a lost or larger explanation are listed one by one.

The controls are known differences with the candidate's exact answer, each against the releases that show it; one that is gone
fails like an entry. Against any other release the same question counts like the rest, and where the release
is held against itself neither a control nor an entry is expected. One is planted: the candidate is asked
another question, so a row lost behind `SERVICE` is there to find whatever the release. Without it there is no verdict.

## What it can't see

The page names every time what neither part asks (`UNASKED` in [verdict.py](verdict.py)). The W3C SPARQL cases aren't asked: they have their own suite. Ten W3C
ontologies are left out by name in [cases.py](cases.py): the last release's server ended or stayed silent on nine of them, and one
passes the run's memory cap of 3 GiB a server. A fault both releases have doesn't show. Some stores ask little: 131 of the 456 W3C ontologies have no name to ask about, only every
statement and their state, and under `owl2-dl` both releases refuse 110 of them and 43 of the random ones.

## What the design rests on

*Randomized Differential Testing of RDF Stores* (Yang et al., 2023) gives several stores the same graph and random queries;
*Vive la Différence: Practical Diff Testing of Stateful Applications* (Zhu et al., 2025) asks an old and a new version the same and
shows the developer each difference. How answers are compared follows our note *When answers count as the same*; that the run
counts what was compared, not what was generated, follows *Measuring what a test generator reaches*.
