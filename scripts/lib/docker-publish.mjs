// `docker run` with a port that docker picks.
//
// Docker takes a free port of the host's ephemeral range and binds it a moment
// later. An outgoing connection gets its port from the same range, so another
// process may have it by then, and `docker run` ends with 125 and `address
// already in use`. That says nothing about the image or the check, and the next
// attempt gets another port. Every other failure is the caller's to report.

const PORT_TAKEN = /address already in use|port is already allocated/i;

/**
 * Starts `container` with `docker(args)`, up to `attempts` times. Answers the
 * last `docker run`; when it failed, the container it may have created is gone.
 */
export function runOnFreePort(docker, container, args, attempts = 3) {
  for (let attempt = 1; ; attempt += 1) {
    const run = docker(args);
    if (run.status === 0) return run;
    docker(['rm', '-f', container]);
    if (run.status !== 125 || !PORT_TAKEN.test(run.stderr ?? '') || attempt >= attempts) return run;
    console.error(`the port docker picked was taken in between; starting ${container} once more`);
  }
}
