# Vendored ontology fixtures

Copies of published vocabularies, committed so that tests are hermetic. Tests must not depend on network downloads or upstream changes; that dependency is how the SOSA/SSN mix-up went unnoticed until 2026-09-25.

| File | Source | `Accept` |
|---|---|---|
| `dcat.ttl` | <https://www.w3.org/ns/dcat.ttl> | `text/turtle` |
| `dcterms.ttl` | <https://www.dublincore.org/specifications/dublin-core/dcmi-terms/dublin_core_terms.ttl> | `text/turtle` |
| `foaf.rdf` | <https://xmlns.com/foaf/spec/index.rdf> | `application/rdf+xml` |
| `odrl.ttl` | <https://www.w3.org/ns/odrl/2/ODRL22.ttl> | `text/turtle` |
| `org.ttl` | <https://www.w3.org/ns/org.ttl> | `text/turtle` |
| `prov.ttl` | <https://www.w3.org/ns/prov.ttl> | `text/turtle` |
| `skos.rdf` | <https://www.w3.org/2009/08/skos-reference/skos.rdf> | `application/rdf+xml` |
| `sosa.ttl` | <https://www.w3.org/ns/sosa/> | `text/turtle` |
| `ssn.ttl` | <https://www.w3.org/ns/ssn/ssn.ttl> | `text/turtle` |
| `time.ttl` | <https://www.w3.org/2006/time.ttl> | `text/turtle` |
| `vcard.ttl` | <https://www.w3.org/2006/vcard/ns.ttl> | `text/turtle` |

- Refresh deliberately: fetch a file from its source with that `Accept` header (several W3C namespaces use content negotiation), review the diff, and re-run the tests.
- As to provenance and licences, each file is an unmodified copy of its source, redistributed under the original publisher's terms:
  - DCAT, Time: Creative Commons Attribution 4.0, as the files say; Time's names W3C's and OGC's rights too
  - ORG: Open Data Commons Public Domain Dedication and License 1.0, as the file says
  - SOSA, SSN: W3C Software and Document License and OGC Software License, as the files say
  - ODRL: the W3C notice the file links
  - PROV-O, SKOS, vCard, whose files name none: W3C Software and Document License
  - FOAF, whose file names none: Creative Commons Attribution 1.0
  - DCMI Metadata Terms, whose file names none: Creative Commons Attribution 4.0

Last full refresh: 2026-09-25.
