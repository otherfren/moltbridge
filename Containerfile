# The static program and nothing else. scripts/build-release.sh first, then
#   podman build -t molt-bridge -f Containerfile dist
FROM scratch
ARG TARGETARCH
COPY COPYING /COPYING
COPY --chmod=0755 ${TARGETARCH}/molt-bridge /usr/local/bin/molt-bridge
# two directories, 0700, one volume each: only the first belongs in a backup
COPY --chown=65532:65532 state/ /var/lib/
USER 65532:65532
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/molt-bridge"]
CMD ["run"]
