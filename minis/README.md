# MiniS

Cascade's sandbox platform, without a daemon and without root.

- **Images** (`minis import name layer.tar...`): layers unpacked over each other with OCI whiteouts; no path may
  leave the root, and nothing is written through a symbolic link.
- **Registries** (`minis pull nginx:1.27`, `ghcr.io/org/app:v1`): the manifest for this machine's architecture and every
  layer come down over the Cascade network stack, each layer checked against its digest, with the image's
  environment, entrypoint and command kept beside it.
- **Builds** (`minis build -t app:1 [-f Dockerfile] [--build-arg k=v] [--build-context name=dir] dir`): `FROM` (pulled
  when missing, `scratch`, stages), `RUN` (in the new root, with the host's network), `COPY` and `ADD` (from the
  context, an earlier stage or a named context, with `.dockerignore`), `ENV`, `ARG`, `WORKDIR`, `USER`, `EXPOSE`,
  `VOLUME`, `CMD` and `ENTRYPOINT`. Not done: `RUN --mount`, `ADD` from a URL, `HEALTHCHECK`, `ONBUILD`, heredocs.
- **Containers** (`minis run container.json`): user, mount, PID, UTS, IPC and network namespaces; a fresh `/proc`,
  `/tmp` and minimal `/dev`; `pivot_root`; read-only roots; bind mounts; `no_new_privs`; cgroup v2 memory, CPU and
  process limits under the caller's own cgroup. `"ports": [{"host": 8080, "container": 3000}]` publishes a port of a
  container with its own network (the runner joins the container's network namespace, which needs root); `"log"`
  appends the output to a file; the image's command and environment fill in what the container leaves out.
- **Stacks** (`minis up stack.json`): services in dependency order, a number of copies each, restarted by policy
  (`never`, `on-failure`, `always`) with a growing pause, TCP health checks.

```json
{ "name": "web", "image": "alpine", "command": ["/bin/sh", "-c", "httpd -f -p 8080"],
  "network": "host", "readOnly": true, "limits": { "memory": 268435456, "cpus": 1, "pids": 128 } }
```

- **Kubernetes manifests** (`minis apply deploy.yaml`, `minis convert`): Pods, Deployments, ReplicaSets,
  StatefulSets, DaemonSets and Jobs become services with their replicas, restart policy, limits, probes and
  host-path volumes; Services, ConfigMaps and the like are listed as skipped.
- **State** (`minis ps`, `minis status`, `minis prune`): what ran, as JSON, for Cascade's sandbox view.
- **Registries**: Cascade pulls Docker and OCI images (gzip layers, digests checked) and imports them.

Not done yet (marked `shortcut:` in the code): a seccomp filter, acting on failed health checks, health
commands run inside the container, networks between containers, YAML anchors.

## Standalone app

`minis-gui` (folder `app/`) is MiniS in a window of its own, with the Sandboxes view of Cascade: containers with
status and limits, stacks drawn as a service graph, the image store with a pull box, a manifest box with a
preview, and a form to run one command. It refreshes every few seconds. Run it from the workspace with
`cargo run -p minis-app` (the `ui/` folder is found in the source tree; installed, keep `ui/` beside the binary or
set `MINIS_APP_UI`). Containers start only on Linux (or through WSL on Windows, using `wsl -e minis`); elsewhere
the window opens with "MiniS needs Linux" and still shows the images and previews manifests. Pulling goes through `minis pull`. Its own files (layers, stack logs) live in `MINIS_APP_DATA`, by default
`~/.local/share/minis-app` or `%LOCALAPPDATA%\minis-app`.
