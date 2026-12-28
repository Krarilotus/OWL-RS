package nrese.dl;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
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
 * reading of it takes. The tasks here take known times, seconds apart, side by side.
 *
 * <p>And a process of its own is asked about the ontology OWL API read, or not at all.
 */
public final class LimitsTest {
    private static final long LIMIT = 4000;
    private static final long OWN = 8000;
    private static final String[] ANSWER = {"classified", "hash"};
    private static final List<CompletableFuture<Boolean>> CHECKS = new ArrayList<>();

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

    /** The task's status, a part of its detail, and its time in milliseconds, from and to. */
    private static void check(String what, Task task, String status, String detail, long from, long to) {
        later(() -> {
            ExecutorService pool = Executors.newCachedThreadPool(r -> {
                Thread t = new Thread(r);
                t.setDaemon(true);
                return t;
            });
            Runner.Clock clock = new Runner.Clock();
            try {
                String[] got = Runner.ended(pool.submit(() -> task.run(clock)), clock, LIMIT, OWN).result();
                long ms = clock.millis();
                return said(what, got[0].equals(status) && got[1].contains(detail) && ms >= from && ms <= to,
                    got[0] + ", " + ms + " ms, " + got[1]);
            } catch (InterruptedException e) {
                return said(what, false, e.toString());
            } finally {
                pool.shutdownNow();
            }
        });
    }

    /** One process of a reasoner's, as Konclude and ELK 0.4.3 run theirs. */
    private static Process process(Runner.Clock clock, String seconds) throws Exception {
        clock.go();
        Process p = new ProcessBuilder("sleep", seconds).start();
        Runner.await(p);
        clock.answer();
        return p;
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
                Path file = Files.createTempFile("conversion", ".ofn");
                Runner.convert(ontology("e:b"), file, new Runner.Clock(), read -> ontology(again));
                return said(what, taken, "taken");
            } catch (Exception e) {
                return said(what, !taken && e.getMessage().contains("the conversion changes the ontology"), e.toString());
            }
        });
    }

    public static void main(String[] args) throws Exception {
        check("an answer inside the limit, a slow reading after it", clock -> {
            Thread.sleep(1000);
            clock.answer();
            Thread.sleep(4000);
            return ANSWER;
        }, "classified", "hash", 1000, 3900);
        check("no answer within the limit", clock -> {
            Thread.sleep(60_000);
            return ANSWER;
        }, "timeout", "", LIMIT, 20_000);
        check("an answer after the limit, before anybody looked", clock -> {
            Thread.sleep(LIMIT + 1);
            clock.answer();
            return ANSWER;
        }, "timeout", "", LIMIT, 20_000);
        check("a reasoner that ends itself just after the limit", clock -> {
            Thread.sleep(LIMIT + 1);
            throw new IllegalStateException("its own time is over");
        }, "timeout", "", LIMIT, 20_000);
        check("a reasoner that fails inside the limit", clock -> {
            throw new IllegalStateException("broken");
        }, "error", "java.lang.IllegalStateException: broken", 0, 3900);
        check("an answer whose reading never ends", clock -> {
            clock.answer();
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our reading of the answer ended at its limit", 0, 3900);
        check("an answer whose reading fails", clock -> {
            clock.answer();
            throw new IllegalStateException("broken");
        }, "error", "our reading of the answer failed: java.lang.IllegalStateException: broken", 0, 3900);
        check("a process whose file takes us long to convert", clock -> {
            clock.reset();
            Thread.sleep(4000);
            process(clock, "1");
            return ANSWER;
        }, "classified", "hash", 1000, 3900);
        check("a process whose file we never finish", clock -> {
            clock.reset();
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our conversion of the file ended at its limit", 0, 0);
        check("a process whose file we can't convert", clock -> {
            clock.reset();
            throw new IllegalStateException("broken");
        }, "error", "our conversion of the file failed: java.lang.IllegalStateException: broken", 0, 0);
        check("two processes of one task, each inside the limit, together past it", clock -> {
            clock.reset();
            process(clock, "2.5");
            process(clock, "2.5");
            return ANSWER;
        }, "timeout", "", LIMIT, 20_000);
        later(() -> {
            // Given up at the limit, a process doesn't run on beside the next task.
            Process[] started = new Process[1];
            Thread task = new Thread(() -> {
                try {
                    started[0] = new ProcessBuilder("sleep", "60").start();
                    Runner.await(started[0]);
                } catch (Exception e) {
                    // Interrupted, as meant.
                }
            });
            try {
                task.start();
                Thread.sleep(1000);
                task.interrupt();
                return said("a process whose task is given up", started[0].waitFor(20, TimeUnit.SECONDS), "it ended");
            } catch (Exception e) {
                return said("a process whose task is given up", false, e.toString());
            }
        });
        conversion("a conversion with the same axioms", "e:b", true);
        conversion("a conversion with another axiom beside a blank individual, as many as before", "e:c", false);
        long wrong = 0;
        for (var check : CHECKS) {
            wrong += check.get() ? 0 : 1;
        }
        System.out.println("TESTS RUN: " + CHECKS.size() + ", wrong: " + wrong);
        System.exit(wrong == 0 ? 0 : 1);
    }
}
