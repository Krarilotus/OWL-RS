# FlowLog (flowlog-rs/flowlog, Apache-2.0; Zhao et al., VLDB 2026): Datalog compiled to a Differential Dataflow
# executable, the mode its authors benchmark. The compiler and the runtime of one pinned commit, from source. The dataflow
# crates are built once here, with FlowLog's own examples, in a shared target directory: a program then compiles offline.
FROM rust:1.90-bookworm
ARG FLOWLOG_COMMIT=07ffd67d96c68dad43e6f13d6325d7b1396a3249
RUN git clone https://github.com/flowlog-rs/flowlog /opt/flowlog/src \
 && cd /opt/flowlog/src && git checkout --detach "${FLOWLOG_COMMIT}" \
 && cargo build --release --locked -p flowlog-compiler \
 && cp target/release/flowlog-compiler /usr/local/bin/ \
 && rm -rf target
ENV FLOWLOG_RUNTIME_PATH=/opt/flowlog/src/flowlog-runtime FLOWLOG_TARGET=/opt/flowlog/target
RUN cd /opt/flowlog/src \
 && for p in graph_analysis/tc graph_analysis/sg program_analysis/cspa program_analysis/csda; do \
      flowlog-compiler "example/$p.dl" -o /tmp/example -T "${FLOWLOG_TARGET}" || exit 1; \
    done \
 && rm -f /tmp/example \
 && chmod -R a+rwX "${FLOWLOG_TARGET}" "${CARGO_HOME}" /opt/flowlog/src
ENV CARGO_NET_OFFLINE=true
ENTRYPOINT ["flowlog-compiler"]
