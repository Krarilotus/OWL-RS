# The reference OWL 2 DL reasoners behind NRESE's own runner (docs/design/owl2-dl.md §11):
# HermiT, ELK and Openllet on OWL API 5.1.20, in one JVM per batch, and KoncludeCLI
# (v0.7.0-1138, static Linux build) and ELK 0.4.3's command line as processes of the runner's.
#   docker build -t nrese-bench/dl-reference benches/reasoning/dl
FROM eclipse-temurin:21-jdk AS build
RUN apt-get update && apt-get install -y --no-install-recommends maven curl unzip && rm -rf /var/lib/apt/lists/*
RUN curl -sSL -o /tmp/konclude.zip https://github.com/konclude/Konclude/releases/download/v0.7.0-1138/Konclude-v0.7.0-1138-Linux-x64-GCC-Static-Qt5.12.10.zip \
 && echo "37216c18f45a80165aec1e76aeefd62d933d6a3f8f134c5aca0707c676fda76e  /tmp/konclude.zip" | sha256sum -c - \
 && unzip -q /tmp/konclude.zip -d /tmp/k && mv /tmp/k/Konclude-* /opt/konclude && rm -rf /tmp/konclude.zip /tmp/k
WORKDIR /src
COPY runner/pom.xml .
RUN mvn -q -B dependency:go-offline
COPY runner/src src
# The runner's own test, with a stand-in for Konclude's program: no image where it fails.
RUN mvn -q -B -o package -DskipTests && KONCLUDE=/tmp/konclude java -cp target/test-classes:target/dl-runner.jar nrese.dl.LimitsTest

# Konclude's build needs libpcre3 and GLib, which newer Ubuntu bases dropped: Debian 12
# with the Temurin JRE copied in.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends libpcre3 libglib2.0-0 && rm -rf /var/lib/apt/lists/*
COPY --from=eclipse-temurin:21-jre /opt/java/openjdk /opt/java/openjdk
ENV PATH=/opt/java/openjdk/bin:$PATH
COPY --from=build /src/target/dl-runner.jar /opt/dl-runner.jar
COPY --from=build /opt/konclude /opt/konclude
# ELK 0.4.3's standalone command line (Apache-2.0), run as a process of its own (Elk043.java).
ADD --checksum=sha256:de1fffafbe0bb19656335b53b4a5a44d8b8feb75e077ad1677ba8a2fb91cac7c https://repo1.maven.org/maven2/org/semanticweb/elk/elk-standalone/0.4.3/elk-standalone-0.4.3.jar /opt/elk-0.4.3/elk-standalone-0.4.3.jar
ENTRYPOINT ["java", "-Xmx8g", "-jar", "/opt/dl-runner.jar"]
