package nrese.dl;

import java.io.BufferedWriter;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicReference;

import org.semanticweb.owlapi.apibinding.OWLManager;
import org.semanticweb.owlapi.model.MissingImportHandlingStrategy;
import org.semanticweb.owlapi.model.OWLAxiom;
import org.semanticweb.owlapi.model.OWLClass;
import org.semanticweb.owlapi.model.OWLNamedIndividual;
import org.semanticweb.owlapi.model.OWLOntology;
import org.semanticweb.owlapi.model.OWLOntologyLoaderConfiguration;
import org.semanticweb.owlapi.model.OWLOntologyManager;
import org.semanticweb.owlapi.model.parameters.Imports;
import org.semanticweb.owlapi.reasoner.InferenceType;
import org.semanticweb.owlapi.reasoner.Node;
import org.semanticweb.owlapi.reasoner.OWLReasoner;
import org.semanticweb.owlapi.reasoner.OWLReasonerFactory;
import org.semanticweb.owlapi.reasoner.SimpleConfiguration;

/**
 * NRESE's runner for the reference reasoners (docs/design/owl2-dl.md §11): one JVM runs a
 * batch of tasks, each with its own timeout, so that start-up is paid once.
 *
 * <pre>
 * java -jar dl-runner.jar batch MANIFEST OUT_TSV OUT_DIR [TIMEOUT_SECONDS]
 * </pre>
 *
 * A manifest line is {@code id<TAB>reasoner<TAB>task<TAB>premise[<TAB>conclusion]}:
 * reasoner {@code hermit}, {@code elk} (0.6.0), {@code openllet}, {@code konclude} or
 * {@code elk-0.4.3} (processes of their own, see {@link Konclude} and {@link Elk043}); task {@code consistency},
 * {@code entailment} (premise entails every logical axiom of the conclusion),
 * {@code classify} or {@code realise}; or {@code ntriples}, any reasoner: the premise converted to
 * {@code OUT_DIR/id.nt} for systems that read RDF. A result line is
 * {@code id<TAB>reasoner<TAB>task<TAB>status<TAB>millis<TAB>detail<TAB>beside}, millis and
 * beside as {@link Clock} says, status one of
 * {@code consistent}, {@code inconsistent}, {@code entailed}, {@code not-entailed},
 * {@code classified} (detail: the taxonomy's SHA-256), {@code realised} (detail: the
 * realisation's SHA-256, {@code OUT_DIR/id.reasoner.real}), {@code unsupported},
 * {@code timeout}, {@code parse-error}, {@code error}.
 *
 * <p>The canonical taxonomy ({@code OUT_DIR/id.reasoner.tax}) has one line per class,
 * {@code = rep member}, the representative being the smallest IRI of its equivalence
 * class ({@code owl:Nothing} for unsatisfiable classes, {@code owl:Thing} for those
 * equivalent to it), and one per direct subsumption between representatives,
 * {@code < sub super}; sorted, so that equal taxonomies have equal hashes.
 */
public final class Runner {
    private static final String THING = "http://www.w3.org/2002/07/owl#Thing";
    private static final String NOTHING = "http://www.w3.org/2002/07/owl#Nothing";

    public static void main(String[] args) throws Exception {
        if (args.length < 4 || !args[0].equals("batch")) {
            System.err.println("usage: batch MANIFEST OUT_TSV OUT_DIR [TIMEOUT_SECONDS]");
            System.exit(2);
        }
        Path manifest = Path.of(args[1]);
        Path out = Path.of(args[2]);
        Path dir = Path.of(args[3]);
        long timeout = args.length > 4 ? Long.parseLong(args[4]) : 60;
        Files.createDirectories(dir);
        ExecutorService pool = Executors.newCachedThreadPool(r -> {
            Thread t = new Thread(r);
            t.setDaemon(true);
            return t;
        });
        try (BufferedWriter w = Files.newBufferedWriter(out, StandardCharsets.UTF_8)) {
            for (String line : Files.readAllLines(manifest, StandardCharsets.UTF_8)) {
                if (line.isBlank() || line.startsWith("#")) {
                    continue;
                }
                String[] f = line.split("\t");
                String id = f[0], reasoner = f[1], task = f[2];
                String premise = f[3], conclusion = f.length > 4 ? f[4] : null;
                AtomicReference<OWLReasoner> running = new AtomicReference<>();
                Clock clock = new Clock();
                Future<String[]> future = pool.submit(
                    () -> run(id, reasoner, task, premise, conclusion, dir, running, clock));
                End end = ended(future, clock, timeout * 1000, BESIDE_SECONDS * 1000);
                String[] result = end.result();
                if (end.abandoned()) {
                    OWLReasoner r = running.get();
                    if (r != null) {
                        try {
                            r.interrupt();
                        } catch (RuntimeException ignored) {
                            // Some reasoners can't be interrupted; the thread is a daemon.
                        }
                    }
                    future.cancel(true);
                }
                w.write(String.join("\t", id, reasoner, task, result[0], Long.toString(clock.millis()),
                    clean(result[1]), clock.beside()));
                w.newLine();
                w.flush();
                if (end.abandoned() || result[0].equals("timeout")) {
                    // The task may still be running: a fresh JVM for the rest (the driver
                    // resumes; exit 3 asks for that). A process of it is ended first.
                    pool.shutdownNow();
                    pool.awaitTermination(5, TimeUnit.SECONDS);
                    System.exit(3);
                }
            }
        }
        pool.shutdownNow();
        System.exit(0);
    }

    /**
     * The limit on this runner's own work on a task, beside the reasoner: converting its file, reading
     * its answer. Room enough for any file here; whoever waits for a row waits this much longer
     * (reference.py, benches/fast/compete.py: BESIDE_S).
     */
    static final long BESIDE_SECONDS = 300;

    /** How a task ended: its row's status and detail, and whether its thread was left at work. */
    record End(String[] result, boolean abandoned) {}

    /**
     * Waits for a task under two limits, each on its own work; nothing else decides one. The reasoner's
     * holds until its answer is there: none within it is a timeout, however the reasoner ends then. What
     * this runner does beside the reasoner has {@code beside}: past that, or failing, it is an error of
     * ours that says so, never a timeout of the reasoner.
     */
    static End ended(Future<String[]> future, Clock clock, long limit, long beside) throws InterruptedException {
        String[] timeout = {"timeout", ""};
        while (true) {
            try {
                String[] result = future.get(50, TimeUnit.MILLISECONDS);
                return new End(clock.reasonerMillis() > limit ? timeout : result, false);
            } catch (TimeoutException e) {
                if (clock.besideMillis() > beside) {
                    return new End(ours(clock, "ended at its limit"), true);
                }
                if (clock.running() && clock.reasonerMillis() > limit) {
                    return new End(timeout, true);
                }
            } catch (java.util.concurrent.ExecutionException e) {
                String[] failed = failure(e.getCause());
                return new End(clock.reasonerMillis() > limit ? timeout
                    : clock.running() ? failed : ours(clock, "failed: " + failed[1]), false);
            }
        }
    }

    /**
     * Runs a reasoner that is a process of its own. Its time is the process's, from its start to its end;
     * it is ended when its task is given up.
     */
    static Process process(ProcessBuilder command, Clock clock) throws Exception {
        clock.go();
        Process p = command.start();
        try {
            p.waitFor();
        } catch (InterruptedException e) {
            p.destroyForcibly();
            throw e;
        }
        clock.answer();
        return p;
    }

    private static String[] ours(Clock clock, String how) {
        return new String[] {"error", clock.answered()
            ? String.format(java.util.Locale.ROOT, "answered in %.1f s, our reading of the answer %s", clock.reasonerMillis() / 1000.0, how)
            : "our conversion of the file " + how};
    }

    /**
     * A reasoner's time, until its answer is there; what this runner then asks and writes for the
     * canonical form isn't the reasoner's. It doesn't run before the reasoner's own time begins: with the
     * reading of the file ({@link #run}), or with the start of its process ({@link #process}). What this
     * runner did for a process before that stands {@code beside}: {@code convert=12ms axioms=7 sha256=...}.
     * Every row says there which clock it has, since a row's time once held this runner's work too.
     */
    static final class Clock {
        private final long made = System.nanoTime();
        private long since;
        private long total;
        private boolean runs;
        private boolean answered;
        private final StringBuilder beside = new StringBuilder("clock=answer");

        synchronized void stop() {
            if (runs) {
                total += System.nanoTime() - since;
                runs = false;
            }
        }

        /** The reasoner's answer is there: from here on it is this runner's work. */
        synchronized void answer() {
            stop();
            answered = true;
        }

        synchronized boolean answered() {
            return answered;
        }

        synchronized boolean running() {
            return runs;
        }

        /** The reasoner's time so far, all its processes together. */
        synchronized long reasonerMillis() {
            return (total + (runs ? System.nanoTime() - since : 0)) / 1_000_000;
        }

        /** What this runner took beside it so far. */
        synchronized long besideMillis() {
            return sinceMade() - reasonerMillis();
        }

        /** The reasoner's own time begins, or goes on with its next process. */
        synchronized void go() {
            since = System.nanoTime();
            runs = true;
            answered = false;
        }

        synchronized long millis() {
            stop();
            return total / 1_000_000;
        }

        synchronized void beside(String what) {
            beside.append(' ').append(what);
        }

        synchronized String beside() {
            return clean(beside.toString());
        }

        long sinceMade() {
            return (System.nanoTime() - made) / 1_000_000;
        }
    }

    /** Reads an ontology's file. */
    interface Reader {
        OWLOntology read(Path file) throws Exception;
    }

    static void convert(OWLOntology o, Path input, Clock clock) throws Exception {
        convert(o, input, clock, Runner::loadFile);
    }

    /**
     * The ontology in functional syntax for a process of its own, outside the clock, and read again: it
     * has the axioms OWL API read, or there is no comparison. Blank individuals have other names in
     * every reading, so of the axioms with one only the number is held.
     */
    static void convert(OWLOntology o, Path input, Clock clock, Reader reader) throws Exception {
        try (var out = Files.newOutputStream(input)) {
            o.getOWLOntologyManager().saveOntology(o,
                new org.semanticweb.owlapi.formats.FunctionalSyntaxDocumentFormat(), out);
        }
        clock.beside("convert=" + clock.sinceMade() + "ms axioms=" + o.getLogicalAxiomCount()
            + " sha256=" + HexFormat.of().formatHex(
                MessageDigest.getInstance("SHA-256").digest(Files.readAllBytes(input))).substring(0, 16));
        OWLOntology again = reader.read(input);
        if (o.getLogicalAxiomCount() != again.getLogicalAxiomCount() || !named(o).equals(named(again))) {
            throw new IllegalStateException("the conversion changes the ontology: " + o.getLogicalAxiomCount()
                + " logical axioms before, " + again.getLogicalAxiomCount() + " after");
        }
    }

    /** The logical axioms without a blank individual. */
    private static Set<OWLAxiom> named(OWLOntology o) {
        Set<OWLAxiom> axioms = new java.util.HashSet<>(o.getLogicalAxioms());
        axioms.removeIf(a -> !a.getAnonymousIndividuals().isEmpty());
        return axioms;
    }

    static String clean(String s) {
        String one = s.replace('\t', ' ').replace('\n', ' ').replace('\r', ' ');
        return one.length() > 300 ? one.substring(0, 300) : one;
    }

    static String[] failure(Throwable e) {
        String name = e.getClass().getName();
        if (name.contains("Unsupported") || name.contains("UnsupportedEntailment")
            || name.contains("UnsupportedDatatype") || name.contains("OWLReasonerRuntime")
                && String.valueOf(e.getMessage()).toLowerCase().contains("unsupported")) {
            return new String[] {"unsupported", name + ": " + e.getMessage()};
        }
        if (name.contains("OWLOntologyCreation") || name.contains("Parser")) {
            return new String[] {"parse-error", name + ": " + e.getMessage()};
        }
        return new String[] {"error", name + ": " + e.getMessage()};
    }

    static OWLReasonerFactory factory(String name) {
        return switch (name) {
            case "hermit" -> new org.semanticweb.HermiT.ReasonerFactory();
            case "elk" -> new org.semanticweb.elk.owlapi.ElkReasonerFactory();
            case "openllet" -> openllet.owlapi.OpenlletReasonerFactory.getInstance();
            default -> throw new IllegalArgumentException("unknown reasoner " + name);
        };
    }

    /**
     * A reasoner on the ontology, held to no limit by itself: Openllet would keep one by the wall clock,
     * which a host may set, and give up early. It is told so, since without a configuration HermiT
     * passes over the datatypes it doesn't support, and answers.
     */
    static OWLReasoner reasoner(String name, OWLOntology o) {
        return factory(name).createReasoner(o, new SimpleConfiguration(0));
    }

    private static OWLOntology load(String path) throws Exception {
        OWLOntologyManager m = OWLManager.createOWLOntologyManager();
        m.setOntologyLoaderConfiguration(new OWLOntologyLoaderConfiguration()
            .setMissingImportHandlingStrategy(MissingImportHandlingStrategy.SILENT));
        return m.loadOntologyFromOntologyDocument(new File(path));
    }

    /** A reasoner that is a process of its own: this runner reads the file and converts it for it. */
    private interface Outside {
        String[] run(String id, String task, OWLOntology o, Path dir, Clock clock) throws Exception;
    }

    private static final Map<String, Outside> PROCESSES = Map.of("konclude", Konclude::run, "elk-0.4.3", Elk043::run);

    static String[] run(String id, String name, String task, String premise,
            String conclusion, Path dir, AtomicReference<OWLReasoner> running, Clock clock)
            throws Exception {
        Outside process = PROCESSES.get(name);
        if (process == null) {
            clock.go();
        }
        OWLOntology o;
        try {
            o = load(premise);
        } catch (Exception e) {
            return new String[] {"parse-error", e.getClass().getName() + ": " + e.getMessage()};
        }
        if (task.equals("ntriples")) {
            // For systems that read RDF (NRESE): the ontology in N-Triples, OUT_DIR/id.nt.
            try (var out = Files.newOutputStream(dir.resolve(id + ".nt"))) {
                o.getOWLOntologyManager().saveOntology(o,
                    new org.semanticweb.owlapi.formats.NTriplesDocumentFormat(), out);
            }
            return new String[] {"converted", id + ".nt"};
        }
        if (process != null) {
            return process.run(id, task, o, dir, clock);
        }
        OWLReasoner r = reasoner(name, o);
        running.set(r);
        try {
            switch (task) {
                case "consistency": {
                    boolean consistent = r.isConsistent();
                    clock.answer();
                    return new String[] {consistent ? "consistent" : "inconsistent", ""};
                }
                case "entailment": {
                    OWLOntology c;
                    try {
                        c = load(conclusion);
                    } catch (Exception e) {
                        return new String[] {"parse-error",
                            "conclusion: " + e.getClass().getName() + ": " + e.getMessage()};
                    }
                    if (!r.isConsistent()) {
                        clock.answer();
                        return new String[] {"entailed", "the premise is inconsistent"};
                    }
                    Set<OWLAxiom> axioms = new java.util.HashSet<>(c.getLogicalAxioms());
                    if (axioms.isEmpty()) {
                        return new String[] {"entailed", "no logical axioms"};
                    }
                    for (OWLAxiom a : axioms) {
                        if (!r.isEntailmentCheckingSupported(a.getAxiomType())) {
                            return new String[] {"unsupported", "entailment of " + a.getAxiomType()};
                        }
                    }
                    boolean entailed = r.isEntailed(axioms);
                    clock.answer();
                    return new String[] {entailed ? "entailed" : "not-entailed", ""};
                }
                case "classify": {
                    if (!r.isConsistent()) {
                        clock.answer();
                        return new String[] {"inconsistent", ""};
                    }
                    r.precomputeInferences(InferenceType.CLASS_HIERARCHY);
                    clock.answer();
                    return written(dir, id, name, taxonomy(o, r));
                }
                case "realise": {
                    if (!r.isConsistent()) {
                        clock.answer();
                        return new String[] {"inconsistent", ""};
                    }
                    r.precomputeInferences(InferenceType.CLASS_HIERARCHY, InferenceType.CLASS_ASSERTIONS);
                    clock.answer();
                    return realised(dir, id, name, realisation(o, r));
                }
                default:
                    throw new IllegalArgumentException("unknown task " + task);
            }
        } finally {
            r.dispose();
        }
    }

    /** Writes a taxonomy and answers with its hash. */
    static String[] written(Path dir, String id, String name, String tax) throws Exception {
        Files.writeString(dir.resolve(id + "." + name + ".tax"), tax, StandardCharsets.UTF_8);
        MessageDigest sha = MessageDigest.getInstance("SHA-256");
        return new String[] {"classified",
            HexFormat.of().formatHex(sha.digest(tax.getBytes(StandardCharsets.UTF_8)))};
    }

    /** Writes a realisation and answers with its hash. */
    static String[] realised(Path dir, String id, String name, String realisation) throws Exception {
        Files.writeString(dir.resolve(id + "." + name + ".real"), realisation, StandardCharsets.UTF_8);
        MessageDigest sha = MessageDigest.getInstance("SHA-256");
        return new String[] {"realised",
            HexFormat.of().formatHex(sha.digest(realisation.getBytes(StandardCharsets.UTF_8)))};
    }

    /**
     * The canonical realisation: one line {@code a individual rep} per direct type of every
     * named individual, the type given by its representative as in the taxonomy
     * ({@code owl:Thing} for an individual with no other type); sorted.
     */
    static String realisation(OWLOntology o, OWLReasoner r) {
        TreeSet<String> lines = new TreeSet<>();
        for (OWLNamedIndividual i : o.getIndividualsInSignature(Imports.INCLUDED)) {
            for (Node<OWLClass> type : r.getTypes(i, true)) {
                lines.add("a " + i.getIRI() + " " + representative(type));
            }
        }
        return lines.isEmpty() ? "" : String.join("\n", lines) + "\n";
    }

    static OWLOntology loadFile(Path path) throws Exception {
        return load(path.toString());
    }

    static String representative(Node<OWLClass> node) {
        if (node.isBottomNode()) {
            return NOTHING;
        }
        if (node.isTopNode()) {
            return THING;
        }
        String best = null;
        for (OWLClass c : node.getEntities()) {
            String iri = c.getIRI().toString();
            if (best == null || iri.compareTo(best) < 0) {
                best = iri;
            }
        }
        return best;
    }

    static String taxonomy(OWLOntology o, OWLReasoner r) {
        TreeSet<String> lines = new TreeSet<>();
        List<OWLClass> classes = new ArrayList<>(o.getClassesInSignature(Imports.INCLUDED));
        classes.add(o.getOWLOntologyManager().getOWLDataFactory().getOWLThing());
        classes.add(o.getOWLOntologyManager().getOWLDataFactory().getOWLNothing());
        Set<String> done = new java.util.HashSet<>();
        for (OWLClass c : classes) {
            Node<OWLClass> node = r.getEquivalentClasses(c);
            String rep = representative(node);
            lines.add("= " + rep + " " + c.getIRI());
            if (!done.add(rep) || node.isBottomNode()) {
                continue;
            }
            for (Node<OWLClass> sup : r.getSuperClasses(c, true)) {
                lines.add("< " + rep + " " + representative(sup));
            }
        }
        return String.join("\n", lines) + "\n";
    }
}
