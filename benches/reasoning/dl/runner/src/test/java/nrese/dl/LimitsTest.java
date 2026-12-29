package nrese.dl;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

import org.semanticweb.owlapi.apibinding.OWLManager;
import org.semanticweb.owlapi.model.IRI;
import org.semanticweb.owlapi.model.OWLDataFactory;
import org.semanticweb.owlapi.model.OWLOntology;

/**
 * What this runner promises whoever reads its rows, run when the kit's image is built (Dockerfile).
 *
 * <p>A task has two limits, each on its own work ({@link Runner#ended}): the reasoner's, until its
 * answer is there, and this runner's, for what it does beside the reasoner. No answer within the
 * limit is a timeout, however the reasoner ends; an answer within it never is, however long our
 * work before or after it takes. The tasks here take known times, seconds apart, side by side.
 *
 * <p>Konclude's go the way of a real task, with a stand-in for its program: {@code KONCLUDE} names
 * the file it is written to. It does what a class in the ontology says.
 */
public final class LimitsTest {
    private static final long LIMIT = 4000;
    private static final long OWN = 60_000;
    private static final String[] ANSWER = {"classified", "hash"};
    private static final String ENDLESS = "7321";
    private static final String STAND_IN = """
        #!/bin/sh
        for a; do [ "$before" = -i ] && in=$a; [ "$before" = -o ] && out=$a; before=$a; done
        says() { grep -q "e:$1>" "$in"; }
        [ -z "$out" ] || echo "Ontology(<e:o>)" > "$out"
        if says Endless; then exec sleep %s; fi
        if says Slow; then sleep 2.5; fi
        if says Contradiction; then echo "{error} >> a later step failed."; echo "{info} >> Ontology is inconsistent."; exit 0; fi
        if says Unread; then echo "{error} >> File not found."; fi
        echo "{info} >> Ontology is consistent."
        if says Crash; then exit 139; fi
        """.formatted(ENDLESS);
    private static final List<CompletableFuture<Boolean>> CHECKS = new ArrayList<>();
    private static Path dir;

    private interface Task {
        String[] run(Runner.Clock clock) throws Exception;
    }

    private static boolean said(String what, boolean right, String got) {
        System.out.println((right ? "ok    " : "WRONG ") + what + ": " + got);
        return right;
    }

    private static void later(Supplier<Boolean> check) {
        CHECKS.add(CompletableFuture.supplyAsync(check, r -> new Thread(r).start()));
    }

    /** The task's status, a part of its detail or of what stands beside it, and its time in milliseconds, from and to. */
    private static void check(String what, long limit, long own, Task task, String status, String detail, long from, long to) {
        later(() -> {
            ExecutorService pool = Executors.newCachedThreadPool(r -> {
                Thread t = new Thread(r);
                t.setDaemon(true);
                return t;
            });
            Runner.Clock clock = new Runner.Clock();
            try {
                Future<String[]> future = pool.submit(() -> task.run(clock));
                String[] got = Runner.ended(future, clock, limit, own).result();
                long ms = clock.millis();
                return said(what, got[0].equals(status) && (got[1] + clock.beside()).contains(detail) && ms >= from && ms <= to,
                    got[0] + ", " + ms + " ms, " + got[1] + " | " + clock.beside());
            } catch (InterruptedException e) {
                return said(what, false, e.toString());
            } finally {
                pool.shutdownNow();
            }
        });
    }

    /** A reasoner in this JVM: its time begins with its reading of the file. */
    private static void reasoner(String what, Task task, String status, String detail, long from, long to) {
        check(what, LIMIT, 8000, clock -> {
            clock.go();
            return task.run(clock);
        }, status, detail, from, to);
    }

    /** Konclude's task on an ontology of {@code classes} classes, one of them named {@code says}. */
    private static Task konclude(String task, String says, int classes) throws Exception {
        StringBuilder text = new StringBuilder("Ontology(<e:o> Declaration(Class(<e:" + says + ">))\n");
        for (int i = 0; i < classes; i++) {
            text.append("SubClassOf(<e:c" + i + "> <e:c" + (i + 1) + ">)\n");
        }
        Path file = Files.writeString(Files.createTempFile(dir, says, ".ofn"), text.append(")\n"));
        return clock -> Runner.run(says, "konclude", task, file.toString(), null, dir, new AtomicReference<>(), clock);
    }

    /** The outside check's question to HermiT: is an individual with this value one of the things? */
    private static Task entailed(String value) {
        return clock -> {
            clock.go();
            return new String[] {Entail.answer(new String[] {"hermit", "<e:p> a <http://www.w3.org/2002/07/owl#DatatypeProperty> . "
                + "<e:i> a <http://www.w3.org/2002/07/owl#NamedIndividual> ; <e:p> " + value + " .",
                "T http://www.w3.org/2002/07/owl#Thing e:i"}), ""};
        };
    }

    private static boolean endless() {
        return ProcessHandle.allProcesses().anyMatch(p -> p.info().arguments().map(a -> a[a.length - 1].equals(ENDLESS)).orElse(false));
    }

    private static OWLOntology ontology(String above) throws Exception {
        OWLDataFactory f = OWLManager.getOWLDataFactory();
        OWLOntology o = OWLManager.createOWLOntologyManager().createOntology();
        var a = f.getOWLClass(IRI.create("e:a"));
        o.getOWLOntologyManager().addAxiom(o, f.getOWLSubClassOfAxiom(a, f.getOWLClass(IRI.create(above))));
        o.getOWLOntologyManager().addAxiom(o, f.getOWLClassAssertionAxiom(a, f.getOWLAnonymousIndividual()));
        return o;
    }

    /** An ontology with a blank individual, read back as the one that says {@code a ⊑ again}: is it taken? */
    private static void conversion(String what, String again, boolean taken) {
        later(() -> {
            try {
                Path file = Files.createTempFile(dir, "conversion", ".ofn");
                Runner.convert(ontology("e:b"), file, new Runner.Clock(), read -> ontology(again));
                return said(what, taken, "taken");
            } catch (Exception e) {
                return said(what, !taken && e.getMessage().contains("the conversion changes the ontology"), e.toString());
            }
        });
    }

    public static void main(String[] args) throws Exception {
        if (System.getenv("KONCLUDE") == null) {
            throw new IllegalStateException("KONCLUDE names the file for the stand-in, never the real program");
        }
        dir = Files.createTempDirectory("limits");
        Path program = Files.writeString(Path.of(Konclude.BINARY), STAND_IN);
        program.toFile().setExecutable(true);

        reasoner("an answer inside the limit, a slow reading after it", clock -> {
            Thread.sleep(1000);
            clock.answer();
            Thread.sleep(5000);
            return ANSWER;
        }, "classified", "hash", 1000, 3900);
        reasoner("no answer within the limit", clock -> {
            Thread.sleep(60_000);
            return ANSWER;
        }, "timeout", "", LIMIT, 20_000);
        reasoner("an answer after the limit, before anybody looked", clock -> {
            Thread.sleep(LIMIT + 1);
            clock.answer();
            return ANSWER;
        }, "timeout", "", LIMIT, 20_000);
        reasoner("a reasoner that ends itself just after the limit", clock -> {
            Thread.sleep(LIMIT + 1);
            throw new IllegalStateException("its own time is over");
        }, "timeout", "", LIMIT, 20_000);
        reasoner("a reasoner that fails inside the limit", clock -> {
            throw new IllegalStateException("broken");
        }, "error", "java.lang.IllegalStateException: broken", 0, 3900);
        reasoner("an answer whose reading never ends", clock -> {
            clock.answer();
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our reading of the answer ended at its limit", 0, 3900);
        reasoner("an answer whose reading fails", clock -> {
            clock.answer();
            throw new IllegalStateException("broken");
        }, "error", "our reading of the answer failed: java.lang.IllegalStateException: broken", 0, 3900);

        check("our work before a reasoner takes longer than its limit", LIMIT, OWN, clock -> {
            Thread.sleep(6000);
            clock.go();
            Thread.sleep(1000);
            clock.answer();
            return ANSWER;
        }, "classified", "hash", 1000, 3900);
        check("our work before a reasoner never ends", LIMIT, 8000, clock -> {
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our conversion of the file ended at its limit", 0, 0);
        check("our work before a reasoner fails", LIMIT, OWN, clock -> {
            throw new IllegalStateException("broken");
        }, "error", "our conversion of the file failed: java.lang.IllegalStateException: broken", 0, 0);

        // Reading and converting this file takes far longer than the limit, and yet Konclude is asked.
        check("Konclude, a file we load for longer than its limit", 1, OWN, konclude("consistency", "Endless", 100_000), "timeout", "convert=", 1, 20_000);
        check("Konclude answers", LIMIT, OWN, konclude("consistency", "Plain", 1), "consistent", "", 0, 3900);
        check("Konclude crashes after its answer", LIMIT, OWN, konclude("consistency", "Crash", 1), "error", "exit 139", 0, 3900);
        check("Konclude finds a contradiction, and says what it can't do then", LIMIT, OWN, konclude("classify", "Contradiction", 1), "inconsistent", "", 0, 3900);
        check("Konclude calls a file it couldn't read consistent", LIMIT, OWN, konclude("consistency", "Unread", 1), "error", "File not found", 0, 3900);
        check("Konclude's two processes for a realisation, each inside the limit", LIMIT, OWN, konclude("realise", "Slow", 1), "timeout", "", LIMIT, 20_000);

        // An answer that passes over what the reasoner doesn't know would count as one.
        Path date = Files.writeString(dir.resolve("date.ofn"),
            "Ontology(<e:o> DataPropertyAssertion(<e:p> <e:i> \"2020-01-01\"^^<http://www.w3.org/2001/XMLSchema#date>))");
        check("HermiT, a datatype it doesn't support", 60_000, OWN, clock ->
            Runner.run("date", "hermit", "consistency", date.toString(), null, dir, new AtomicReference<>(), clock), "unsupported", "UnsupportedDatatype", 0, 60_000);

        check("HermiT in the outside check, the same datatype", 60_000, OWN, entailed("\"2020-01-01\"^^<http://www.w3.org/2001/XMLSchema#date>"),
            "unsupported", "UnsupportedDatatype", 0, 60_000);
        check("HermiT in the outside check, an integer", 60_000, OWN, entailed("1"), "c1", "", 0, 60_000);

        conversion("a conversion with the same axioms", "e:b", true);
        conversion("a conversion with another axiom beside a blank individual, as many as before", "e:c", false);
        long wrong = 0;
        for (var check : CHECKS) {
            wrong += check.get() ? 0 : 1;
        }

        // Given up at its limit, a process doesn't run on beside the next task.
        Task endless = konclude("consistency", "Endless", 1);
        Runner.Clock clock = new Runner.Clock();
        Thread task = new Thread(() -> {
            try {
                endless.run(clock);
            } catch (Exception e) {
                // Interrupted, as meant.
            }
        });
        boolean gone = waited(false);  // the one of the check above
        task.start();
        boolean ran = gone && waited(true);
        task.interrupt();
        wrong += said("a process whose task is given up", ran && waited(false), ran ? "it ran" : gone ? "it never ran" : "an earlier one still runs") ? 0 : 1;
        System.out.println("TESTS RUN: " + (CHECKS.size() + 1) + ", wrong: " + wrong);
        System.exit(wrong == 0 ? 0 : 1);
    }

    /** Whether an endless process is there, or gone, within 20 s. */
    private static boolean waited(boolean there) throws InterruptedException {
        for (int i = 0; i < 200 && endless() != there; i++) {
            Thread.sleep(100);
        }
        return endless() == there;
    }
}
