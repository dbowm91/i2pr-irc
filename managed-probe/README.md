# Managed IRC probe

This is an experimental qualification application, not the standalone bouncer.
It uses the public, revision-pinned I2PR SDK over inherited stdin/stdout and
requires only the SAM capability. It creates and closes one transient SAM
session through the router-owned private gateway. It neither opens host sockets
nor starts a runtime, worker thread, public listener, or IRC peer connection.
It has no operator credentials or chat history.

The qualification workflow builds a static ELF, temporarily adds one test to
the exact router qualification source, and invokes the existing signed-package
installation, explicit publisher trust, SAM-only grant, secured apphost and
production appd catalog paths. It does not modify the router sandbox. The
probe's small transcript contains only bounded outcome labels and the launch
instance, not the SAM destination. LocalService is not requested.

This is a development-only pinned SDK experiment, not a released dependency
or installable IRC service. The independent native standalone daemon remains
the functional bouncer. Managed IRC authentication, local service ingress,
stream transport injection, persistent encrypted storage and a single-threaded
runtime must be qualified before managed bouncer support can be claimed.
