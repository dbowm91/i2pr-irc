# Managed IRC probe

This is an experimental qualification application, not the standalone bouncer.
It uses the public, revision-pinned I2PR SDK over inherited stdin/stdout and
qualifies separate SAM-only and LocalService-only capability profiles. It creates and closes one transient SAM
session through the router-owned private gateway. It neither opens host sockets
nor starts a runtime, worker thread, public listener, or IRC peer connection.
It has no operator credentials or chat history. The LocalService probe accepts one synthetic IRC PING through a daemon-owned ephemeral IPv4 loopback listener, parses it with the canonical IRC wire crate, returns only a fixed PONG, then closes and unpublishes. The signed fixture grants only LocalService for this mode; it has neither a SAM grant nor a host socket.

The qualification workflow builds a static ELF, temporarily adds one test to
the exact router qualification source, and invokes the existing signed-package
installation, explicit publisher trust, SAM-only grant, secured apphost and
production appd catalog paths. It does not modify the router sandbox. The
probe's small transcript contains only bounded outcome labels and the launch
instance, not the SAM destination. No LocalService is requested or granted to the SAM probe; no SAM is requested or granted to the local-wire probe.

This is a development-only pinned SDK experiment, not a released dependency
or installable IRC service. The independent native standalone daemon remains
the functional bouncer. Managed IRC authentication, production multi-client local service ingress,
actual SAM IRC peer streaming and stream transport injection, persistent encrypted storage and a single-threaded
runtime must be qualified before managed bouncer support can be claimed.
