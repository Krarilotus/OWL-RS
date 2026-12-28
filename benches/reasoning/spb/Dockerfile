# The LDBC Semantic Publishing Benchmark 2.0 driver (Apache-2.0), built as its README says: Apache Ant,
# `ant build-basic-querymix`: its queries in standard SPARQL 1.1, the same for every system.
# Pinned to a commit; its javac source and target are 1.7, so it builds on JDK 11.
#
#   docker build -t nrese-bench/spb-driver benches/reasoning/spb
#   docker run --rm nrese-bench/spb-driver cat /spb/build.txt
#
# /spb holds the build's dist/: the driver jar, definitions.properties and data/ (ontologies, reference
# datasets, queries, validation answers). /spb/build.txt says what was built: commit, Ant, JDK, and
# the jar's SHA-256.
FROM alpine/git AS source
ARG SPB_COMMIT=91b98aafc7dc3e7e8a99d1eb3201bc55b1fdb512
RUN git clone --quiet https://github.com/ldbc/ldbc_spb_bm_2.0.git /src \
 && cd /src && git checkout --quiet "$SPB_COMMIT" && git rev-parse HEAD > /commit && rm -rf .git

FROM eclipse-temurin:11-jdk AS build
ARG ANT_VERSION=1.10.15
# Apache's published SHA-512 of apache-ant-1.10.15-bin.tar.gz (archive.apache.org/dist/ant/binaries/).
ARG ANT_SHA512=d78427aff207592c024ff1552dc04f7b57065a195c42d398fcffe7a0145e8d00cd46786f5aa52e77ab0fdf81334f065eb8011eecd2b48f7228e97ff4cb20d16c
ADD https://archive.apache.org/dist/ant/binaries/apache-ant-${ANT_VERSION}-bin.tar.gz /tmp/ant.tar.gz
RUN echo "$ANT_SHA512  /tmp/ant.tar.gz" | sha512sum -c - && tar -xzf /tmp/ant.tar.gz -C /opt && rm /tmp/ant.tar.gz
COPY --from=source /src /src
COPY --from=source /commit /commit
WORKDIR /src
RUN commit=$(cat /commit) \
 && /opt/apache-ant-${ANT_VERSION}/bin/ant -noinput -Drevision.number="${commit%"${commit#???????}"}" build-basic-querymix \
 && jar=$(ls dist/semantic_publishing_benchmark-basic-*.jar) \
 && { echo "commit $commit"; echo "ant $ANT_VERSION"; \
      echo "jdk $(java -version 2>&1 | head -1)"; echo "jar ${jar#dist/}"; \
      echo "sha256 $(sha256sum "$jar" | cut -d' ' -f1)"; } > dist/build.txt \
 && cat dist/build.txt

FROM eclipse-temurin:11-jre
COPY --from=build /src/dist /spb
