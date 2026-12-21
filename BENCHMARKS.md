# Benchmarks

Compared with: Kiri 0.3.3 and Docker 29.10.1.

Measured on Windows 11, 12 threads, 32 GB RAM, RTX 4050, with other programs running. Lower is better.

Linux in WSL2. One container running `/bin/true`, no network, median of 20. Minis is timed as a new process, Kiri through its HTTP API, Docker as a new `docker run --rm --network none busybox /bin/true` process through Docker Desktop (the Windows command line talking to its WSL2 engine, after a warm-up). Docker memory is the daemon and containerd together.

| case | ours | Kiri | Docker |
|---|---|---|---|
| run one container | 6.1 ms | 19.9 ms | 1059 ms |
| memory | 2.6 MB per run | 12 MB daemon | 176 MB daemon |
