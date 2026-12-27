package nrese.dl;

import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

/**
 * A task has two limits, each on its own work ({@link Runner#ended}): the reasoner's, until its
 * answer is there, and this runner's, for what it does beside the reasoner. Run when the kit's
 * image is built (Dockerfile), with stand-ins of known times: no answer within the limit is a
 * timeout, an answer within it never is, however long our reading of it takes.
 */
public final class LimitsTest {
    private static final long LIMIT = 1500;
    private static final long OWN = 1500;
    private static final String[] ANSWER = {"classified", "hash"};
    private static int failed;

    private interface Task {
        String[] run(Runner.Clock clock) throws Exception;
    }

    private static void check(String what, boolean process, Task task, String status, String detail, long from, long to)
            throws Exception {
        ExecutorService pool = Executors.newCachedThreadPool(r -> {
            Thread t = new Thread(r);
            t.setDaemon(true);
            return t;
        });
        Runner.Clock clock = new Runner.Clock();
        String[] got = Runner.ended(pool.submit(() -> task.run(clock)), clock, process, LIMIT, OWN).result();
        long ms = clock.millis();
        boolean right = got[0].equals(status) && got[1].contains(detail) && ms >= from && ms <= to;
        System.out.println((right ? "ok    " : "WRONG ") + what + ": " + got[0] + ", " + ms + " ms, " + got[1]);
        failed += right ? 0 : 1;
        pool.shutdownNow();
    }

    public static void main(String[] args) throws Exception {
        check("an answer inside the limit, a slow reading after it", false, clock -> {
            Thread.sleep(900);
            clock.answer();
            Thread.sleep(1000);
            return ANSWER;
        }, "classified", "hash", 900, 1400);
        check("no answer within the limit", false, clock -> {
            Thread.sleep(60_000);
            return ANSWER;
        }, "timeout", "", LIMIT, 10_000);
        check("an answer after the limit, before anybody looked", false, clock -> {
            TimeUnit.MILLISECONDS.sleep(LIMIT + 1);
            clock.answer();
            return ANSWER;
        }, "timeout", "", LIMIT, 10_000);
        check("an answer whose reading never ends", false, clock -> {
            Thread.sleep(300);
            clock.answer();
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our reading of the answer ended at its limit", 300, 1400);
        check("an answer whose reading fails", false, clock -> {
            clock.answer();
            throw new IllegalStateException("broken");
        }, "error", "our reading of the answer failed: java.lang.IllegalStateException: broken", 0, 1400);
        check("a reasoner that fails before its answer", false, clock -> {
            throw new IllegalStateException("broken");
        }, "error", "java.lang.IllegalStateException: broken", 0, 1400);
        check("a process whose file takes us long to convert", true, clock -> {
            clock.reset();
            Thread.sleep(1000);
            clock.go();
            Thread.sleep(900);
            clock.answer();
            return ANSWER;
        }, "classified", "hash", 900, 1400);
        check("a process whose file we never finish", true, clock -> {
            clock.reset();
            Thread.sleep(60_000);
            return ANSWER;
        }, "error", "our conversion of the file ended at its limit", 0, 100);
        System.out.println("TESTS RUN: 8, wrong: " + failed);
        System.exit(failed == 0 ? 0 : 1);
    }
}
