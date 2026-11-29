/// One shared install/runtime contract for both the GUI and the separately
/// compiled privileged helper. Keeping the value in one source file prevents
/// the app from silently accepting an older helper after its PF behavior
/// changes.
nonisolated enum HelperProtocolVersion {
    /// Bump this on ANY change to the helper: its IPC request contract, its PF
    /// rendering, or its client requirement. `HelperManager.prepare` decides
    /// whether to reinstall by comparing this string alone, so a stale value
    /// means the app reports `helper_already_current` and the old daemon keeps
    /// running forever while every gate passes vacuously. This has now cost two
    /// shipped builds, in both directions:
    ///
    /// - 3.6.0 → 3.7.0: the arm request gained `reviewedBundleDirect`. Left at
    ///   3.6.0, the new field reached a daemon whose allowlist rejected it and
    ///   no session could arm (`Invalid Kill Switch arm request`).
    /// - 3.7.0 → 3.8.0: the reviewed-bundle permit gained the `from any to any`
    ///   that PF requires before `port`. The contract is unchanged, but the
    ///   *renderer* lives in the daemon, so without a bump the fix would never
    ///   have been installed.
    ///
    /// `tooling/scripts/build-core-helper.sh` now fails the build when helper
    /// sources change without this string changing.
    ///
    /// - 3.8.0 → 3.8.4: added `--lifecycle-self-test`, which is test-only and
    ///   changes no runtime behaviour. The gate cannot tell that apart from a
    ///   behavioural change, and that coarseness is deliberate: a missed bump
    ///   costs a silently unupgraded daemon, which has already cost two shipped
    ///   builds, while an unnecessary bump costs one administrator prompt.
    /// - 3.10.3 → 3.11.0: a withdrawal that is expressible as a set of addresses
    ///   now kills only those addresses' states instead of flushing every state
    ///   on the machine. The IPC contract is unchanged apart from an added
    ///   `killedHosts` counter, but the behaviour lives entirely in the daemon,
    ///   so without this bump no installed helper would ever stop flushing.
    /// - 3.11.0 → 3.11.2: the arm commit guard reports which of its two
    ///   conditions failed, and a superseded arm carries the machine-readable
    ///   `KILLSWITCH_ARM_SUPERSEDED` so the app can retry it instead of showing
    ///   the user an error. Both live in the daemon, so a stale one would keep
    ///   emitting the message that misattributed a concurrency failure to the
    ///   user's network.
    /// - 3.11.2 → 3.12.0: Restore Internet sweeps leftover `127.0.0.1` DNS on
    ///   every live service, and Enable refuses to snapshot the Mihomo
    ///   listener as "original DNS". Without this bump, a 64 GUI talking to a
    ///   3.11.2 daemon still restores a missing snapshot as success and can
    ///   open PF with no working resolver.
    /// - 3.12.0 → 3.12.1: The restore sweep reaches services macOS has
    ///   disabled — they keep whatever DNS they were left with, and skipping
    ///   them deleted the snapshot that could have recovered them — and one
    ///   service that will not commit no longer abandons the others. A start
    ///   refused because a core is already running now carries
    ///   `CORE_ALREADY_RUNNING`, so the app's orphaned-core recovery stops
    ///   depending on the wording of an English sentence.
    /// - 3.12.1 → 3.12.2: Every rendered PF rule carries a class `label`
    ///   (`tono-exit`, `tono-bundle`, `tono-control`, …). pfctl was collapsing
    ///   each exact permit into the reviewed-bundle permit that subsumes it: on
    ///   a live armed machine the rendered file held 58 exact permits and the
    ///   kernel held 13 rules with none of them, so nothing about the boundary
    ///   could be measured from a counter. Labels make the rules
    ///   non-interchangeable, so they survive and `pfctl -s labels` attributes
    ///   packets per class. No traffic decision changes — pins render before the
    ///   bundle permits, every rule is `quick`, and a pin permits a subset of
    ///   what the bundle permits. Bumped because the daemon's rule text changed:
    ///   a 3.12.1 daemon renders unlabelled rules and the boundary stays
    ///   unmeasurable while every gate above it passes.
    /// - 3.12.2 → 3.13.0: protected DNS reads and writes go through
    ///   System Configuration instead of forking `networksetup` on every
    ///   connect. Snapshot, Empty/DHCP restore, and the leftover-loopback
    ///   sweep are unchanged; `networksetup` remains the fallback if SC
    ///   refuses. Bumped because the daemon now talks to a different API.
    /// - 3.13.0 → 3.13.1: an arm clears its remembered PF-rule baseline before
    ///   committing the new ruleset. If PF enable, state disposal, or a later
    ///   verification then fails, the next arm performs a conservative full
    ///   state flush instead of comparing against a generation that never
    ///   finished committing and potentially retaining a withdrawn permit.
    /// - 3.13.1 → 3.14.0: helper PF rendering and lifecycle self-tests live in
    ///   their own source files. Behaviour is unchanged; the bump exists so
    ///   installed daemons pick up the same compiled helper.
    /// - 3.14.0 → 3.15.0: helper dispatch, Core supervision, HTTP read/send,
    ///   power-transition gate, and socket server live in their own source
    ///   files. Behaviour is unchanged; the bump exists so installed daemons
    ///   pick up the same compiled helper. Compile and CONTRACT hash now share
    ///   one source-file manifest in `build-core-helper.sh`.
    /// - 3.15.0 → 3.16.0: proxy endpoints may be UDP (hy2 on the same public
    ///   IPv4/port as VLESS TCP). A 3.15.0 daemon rejects `transport: udp` and
    ///   would leave the backup path fail-closed even after the GUI admits it.
    /// - 3.16.0 → 3.17.0: PF permits Apple Continuity on `awdl0`, mDNS 5353 to
    ///   the link-local multicast groups, and IPv6 link-local unicast. Without
    ///   this bump a 3.16.0 daemon keeps dropping Universal Clipboard and
    ///   Sidecar while the GUI thinks the helper is current.
    /// 4.0: sing-box JSON staging/check, protected process replacement, new
    /// signed executable identity. Never accept the old Mihomo daemon.
    /// - 4.0.0 → 4.1.0: PF permits Apple Continuity on `llw0` and `bridge100`,
    ///   bidirectional mDNS (5353), RFC1918 LAN, DHCP, and NDP for Sidecar,
    ///   Universal Clipboard, and local network traffic.
    /// - 4.1.0 → 4.2.0: Root helper adds authenticated self-upgrade endpoint
    ///   `/helper/upgrade` to eliminate administrator password prompts on future updates.
    /// - 4.2.0 → 4.3.0: Enforce strict peer bundle confinement and realpath traversal
    ///   refusal on `/helper/upgrade`.
    /// - 4.3.0 → 4.4.0: Protected DNS recovery retains its snapshot and refuses
    ///   release when any service's DNS cannot be read, instead of treating an
    ///   unreadable service as clean. Existing IPC and authorization are unchanged.
    /// - 4.4.0 → 4.5.0: root-owned full-bundle update transaction, detached
    ///   signatures, durable consumption, independent executor and recovery.
    /// - 4.5.0 → 4.6.0: `/dns/status` keeps reporting `snapshotPresent: true`
    ///   (with the snapshot's service) when the snapshot is loadable but its
    ///   network service's current DNS cannot be read, instead of folding
    ///   that into `snapshotPresent: false`. A 4.5.0 daemon hides the snapshot
    ///   and the GUI refuses to call `/dns/restore`, which can otherwise
    ///   succeed for a renamed or removed service.
    /// - 4.6.0 → 4.7.0: an unreadable `protected-dns.json` no longer bricks
    ///   every release outlet. restore()/enable() quarantine a fatally
    ///   invalid snapshot aside and continue snapshotless (the loopback
    ///   sweep runs; original values are not fabricated), and `/dns/status`
    ///   reports such a file as `snapshotPresent: true` so the app calls
    ///   `/dns/restore` instead of refusing. `--emergency-disarm` still
    ///   refuses to open PF while DNS restoration fails.
    /// - 4.7.0 → 4.8.0: startup recovery no longer arms the emergency PF
    ///   barrier when our own update executor's `launchctl bootout` stops the
    ///   daemon while it waits behind the update lock (a reboot inside the
    ///   consumed→replaced window races the two RunAtLoad jobs). That
    ///   SIGTERM is a clean stop — the executor owns the replacement and
    ///   bootstraps this daemon back — while every other startup failure,
    ///   including a corrupt ledger, still installs the fail-closed barrier.
    /// - 4.8.0 → 4.9.0: consumed update transactions gained reachable
    ///   terminal states. `/update/retire` now also archives a blocked,
    ///   rolled-back, expired or abandoned-replacement attempt after the
    ///   owner's verified Disconnect plus an on-disk component proof
    ///   (original or signed target), and `--emergency-disarm` evaluates the
    ///   same predicates after its verified release; the consumed high-water
    ///   mark is never lowered. `reconcile` re-binds the successor grant to a
    ///   freshly authenticated relaunch when the recorded successor is
    ///   provably gone (different boot, or its audit token resolves to no
    ///   live process), allocating a fresh successor generation without
    ///   changing the proof phase. A 4.8.0 daemon keeps both dead ends.
    /// - 4.9.0 → 4.15.0 (merge-train number; 4.10.0–4.14.0 skipped): startup
    ///   restores PF right after reading the allowed user, before the socket
    ///   server's other initialisation; any later startup failure installs
    ///   the emergency block when protection is wanted (a requested stop
    ///   stays clean); and the emergency block falls back to a Tono-owned
    ///   main ruleset when /etc/pf.conf cannot be loaded.
    /// - 4.15.0 → 4.16.0 (merge-train number): the helper
    ///   holds its own `pfctl -E` enable reference (recorded, released on
    ///   disarm) instead of enabling PF only when it was off, supervises PF
    ///   liveness every ten seconds while armed and reinstalls it when it is
    ///   not filtering, and adds the read-only `GET /killswitch/health`
    ///   (`repairedSinceArm`) the connected app polls.
    /// - 4.16.0 → 4.17.0 (merge-train number): the protected DNS snapshot records
    ///   the network service ID next to its display name, and restore
    ///   writes the original servers back by ID. A service renamed while
    ///   protected used to be swept to automatic DNS with its snapshot
    ///   deleted. When the recorded service no longer exists the snapshot is
    ///   archived aside and `/dns/restore` adds `originalDNSRestored: false`;
    ///   an enumeration without IDs keeps the snapshot and refuses release.
    /// - 4.17.0 → 4.19.0 (merge-train number): PF drops DNS (53/853) to LAN
    ///   and link-local ranges while a tunnel is up.
    /// - 4.19.0 → 4.18.0 (merge-train number from the recorded mapping,
    ///   although it merged after 4.19.0; the app compares helper versions
    ///   only for equality): the owned sing-box config check refuses any
    ///   object whose keys repeat after JSON decoding and Go-style case
    ///   folding, and evaluates its allowlist on the folded keys the core
    ///   itself binds. An older daemon validates the first of a repeated key
    ///   while the core runs the last.
    /// - 4.18.0 → 4.20.0 (merge-train number): PF DHCP permit sends only to the limited broadcast and
    ///   the inbound reply permit keeps no state. An older daemon keeps the
    ///   any-destination DHCP permit.
    /// - 4.20.0 → 4.21.0 (merge-train number): `/helper/upgrade` checks the requesting bundle's seal
    ///   and the candidate helper and core against the installer's Developer ID
    ///   requirement. It refuses a helper that is not strictly newer than the
    ///   running one, so older builds need the administrator install.
    /// - 4.21.0 → 4.22.0 (merge-train number): the
    ///   update ledger has a storage major (`schemaVersion`, absent = 1).
    ///   Additive keys from a newer helper are ignored instead of reading as
    ///   a corrupt ledger, and a higher major is refused as newer evidence.
    /// - 4.22.0 → 4.41.0 (merge-train number): `CoreManager` no
    ///   longer resolves the bound user's home directory when it is
    ///   constructed, only when a start or sync validates the config
    ///   directory. `--emergency-disarm` and `--emergency-reset` build one only
    ///   to stop a stale core before releasing PF, so they now work after the
    ///   bound macOS account was deleted. A 4.22.0 daemon's recovery commands
    ///   fail there and leave PF fail-closed.
    /// - 4.41.0 → 4.42.0 (merge-train number): `--emergency-reset`
    ///   takes Tono's marked block back out of /etc/pf.conf and deletes
    ///   /etc/pf.conf.tono-backup and /etc/hosts.tono-backup once PF is
    ///   released, keeping every line outside the markers. A 4.41.0 reset
    ///   leaves the hook and both backups behind.
    /// - 4.42.0 → 4.43.0 (merge-train number): at every start,
    ///   after executor recovery, the daemon checks whether Tono was removed —
    ///   no running Tono client (by the client signing requirement), no Tono
    ///   app in /Applications or the bound user's ~/Applications (by the
    ///   registered name or by bundle identifier; a bundle whose Info.plist
    ///   cannot be read counts as Tono) and no unfinished update attempt.
    ///   Then it performs the `--emergency-reset` release and removal itself
    ///   and unloads its job, instead of re-arming PF at every boot with no
    ///   app left to release it.
    ///   A 4.42.0 daemon keeps a Mac offline after Tono.app is deleted.
    /// - 4.43.0 → 4.44.0 (merge-train number): `--emergency-reset`
    ///   (and the start-time release after Tono.app was removed, which shares
    ///   its removal step) also deletes /var/run/tono-core/service.sock. The
    ///   socket is owned by the account the helper served, and the app reads
    ///   that owner to refuse another account by name; a 4.43.0 reset leaves
    ///   it until reboot.
    /// - 4.44.0 → 4.45.0: PF renders the reviewed-bundle permit
    ///   (`tono-bundle`) only while a tunnel interface is armed; a tunnel-less
    ///   arm that asks for it gets no permit instead of root web-port egress
    ///   on the physical interface. An older daemon renders it on the
    ///   connect's first arm, before the TUN exists.
    /// - 4.45.0 → 4.46.0: `/core/sync`, `/core/stop`, and the idle loop once
    ///   the Core has exited, take the reviewed-bundle permit out of the loaded anchor
    ///   without a state flush while the Core has no utun; the app's next arm
    ///   with the flag restores it once the tunnel exists; if that fails,
    ///   `/core/sync` fails with the old Core still running. An older daemon
    ///   keeps the permit loaded through every Core restart.
    /// - 4.46.0 → 4.47.0: a DNS release no app reply carries (native update
    ///   preparation, `--emergency-disarm`, `--emergency-reset`) records an
    ///   original that had no service to go back to; the next `/dns/restore`
    ///   reply reports `originalDNSRestored: false` once, and the emergency
    ///   commands print it. When the PF enable-reference record cannot be
    ///   written, the helper holds PF with the kernel's one anonymous
    ///   `pfctl -e` reference and releases the new token. A 4.46.0 daemon
    ///   drops that DNS report and, restarting in a loop, leaks one token per
    ///   start.
    /// - 4.47.0 → 4.48.0: every command the helper runs (`pfctl`, the
    ///   relay-map `curl`) has a 15 s deadline, 3 s for a read-only `pfctl`
    ///   query; past it the child gets SIGTERM, then SIGKILL, and the call
    ///   fails like any other command failure. A query with no answer is never
    ///   read as "no": it stops the chain, and nothing is released, forgotten
    ///   or disabled on it. A 4.47.0 daemon waits on a wedged `pfctl` forever,
    ///   holding its single request thread and with it `/core/stop`.
    /// - 4.48.0 → 4.49.0: a `pfctl -E` killed at its deadline is settled only
    ///   once that child has exited, and claims a listed token only when the
    ///   token's age places it inside the child's lifetime, it was not listed
    ///   before the spawn, and the child's exit was reported promptly. When
    ///   the reference record cannot be written and the release of the new
    ///   token gives no answer, the token stays in memory for disarm, as does
    ///   a token a newer record replaced whose release gives no answer (the
    ///   periodic check retries that one). A 4.48.0 daemon can
    ///   claim, and at disarm release, another program's token under a reused
    ///   PID, and forgets both unanswered tokens.
    /// - 4.49.0 → 4.50.0: a daemon start (every boot), the `status()` heal
    ///   and the supervisor repair render only the saved tunnel interfaces
    ///   that exist at that moment, so a reinstall without a TUN renders the
    ///   no-tunnel form without the Continuity (awdl0, llw0, bridge100), mDNS,
    ///   LAN, link-local, DHCP and NDP passes. The saved state is not
    ///   rewritten. A 4.49.0 daemon loads those passes at every boot, before
    ///   login, from the last session's utun. The six Continuity passes on
    ///   awdl0, llw0 and bridge100 keep no state (`no state` instead of
    ///   `keep state (if-bound)`); the allow set is unchanged.
    /// - 4.50.0 → 4.51.0: helper brick fixes. A daemon start that fails on
    ///   the update store installs the emergency barrier only where Kill
    ///   Switch intent is saved, decided under the update lock when the store
    ///   opened. `/etc/hosts` pins are best-effort at arm, heal, supervisor
    ///   repair and start, and are removed after the release instead of
    ///   before the flush, never failing it; an unsafe hosts file is never
    ///   rewritten, and a FIFO there no longer hangs a read. A release reloads
    ///   a `/etc/pf.conf` the emergency block displaced when it carries
    ///   Tono's hook, without writing it. iPhone/iPad wrapper apps (no
    ///   `Contents`) are not Tono in the removal check. Update verification
    ///   refuses only a loopback proxy on the Core's mixed port (any loopback
    ///   proxy while that port is unknown) and an exact `[127.0.0.1]`
    ///   resolver. A 4.50.0 daemon blocks a never-connected Mac at every boot
    ///   when the store cannot open, fails every arm and release on an
    ///   unusable hosts file, leaves the main ruleset displaced after a
    ///   release, keeps a removed Tono's protection when any wrapper app is
    ///   installed, and blocks native updates on other products' loopback
    ///   proxies, proxy-less VPN services and mixed DNS lists.
    /// - 4.51.0 → 4.52.0: restore and service handoff inspect the snapshot's
    ///   stable owner before writing old DNS. A newer external DNS choice is
    ///   retained and the snapshot archived, not reported as restored. Missing
    ///   identity or read failure still refuses release.
    /// - 4.52.0 → 4.52.1: the hold path keeps an unrecorded PF enable token
    ///   when its listing query gives no answer (only a full listing proves
    ///   it gone), instead of clearing the only handle to a reference that
    ///   may still be held; settling a past-deadline `pfctl -E` throws on a
    ///   non-listing answer instead of claiming the child took none. A 4.52.0
    ///   daemon can leave a token held past disarm with PF enabled.
    /// - 4.52.1 → 4.52.2: `/etc/pf.conf` only declares the kill-switch anchor.
    ///   Boot, including Safe Mode, no longer loads the rule file. The helper
    ///   loads those rules in one `pfctl -f` of a temporary copy while a Core
    ///   is running. Startup, a corrupt update ledger, and a Core that stays
    ///   down release a leftover kill switch and restore a saved DNS snapshot.
    ///   They do not install a block.
    /// - 4.52.2 → 4.52.3: a failed arm commit and a failed sleep barrier
    ///   release the kill switch instead of installing an all-block. Startup
    ///   failure and a failed update rollback do the same, without needing
    ///   the allowed uid.
    /// - 4.52.3 → 4.52.4: `/killswitch/status` no longer loads PF rules.
    ///   The idle supervisor reinstalls only while the Core is running.
    ///   If the app is removed while the helper stays up, the existing
    ///   removal release runs without waiting for the next start. Launch
    ///   does not reinstall from the state file; a Core that is not running
    ///   is released immediately and a saved DNS snapshot is restored.
    /// - 4.52.4 → 4.52.5: `--emergency-disarm` and `--emergency-reset`
    ///   release PF when the update ledger cannot be read. They keep the
    ///   ledger bytes and do not remove the install in that case. A DNS
    ///   restore failure no longer skips the PF release.
    /// - 4.52.5 → 4.52.6: a DNS snapshot restores only its own service.
    ///   Another service left on exactly 127.0.0.1 is not cleared.
    ///   Update disconnect still releases PF when prepare cannot prove a
    ///   foreign loopback proxy or resolver is Tono's. The lifecycle
    ///   read-failure self-test expects that owner-only restore.
    /// - 4.52.6 → 4.52.7: an update ledger whose receipt contains a key this
    ///   build does not know is refused and kept on disk. Additive keys
    ///   outside the receipt are still tolerated.
    /// - 4.52.7 → 4.52.8: after that full release, a crash or hang may add a
    ///   secondary blackhole route for Anthropic's inbound prefixes and
    ///   `/etc/resolver` files for first-party AI suffixes. Arm, disarm, and
    ///   emergency recovery remove them. The commands cannot name a default
    ///   route. A failure leaves the original network open.
    /// - 4.52.8 → 4.52.9: a release whose placeholder rule file cannot be
    ///   written still flushes the anchor and removes the intent, and then
    ///   keeps the standalone emergency main instead of reloading a legacy
    ///   pf.conf that would load the stale rules back. A PF repair records
    ///   repairedSinceArm before it can replace kernel rules, so a repair that
    ///   throws after loading still makes the app re-arm.
    /// - 4.52.9 → 4.52.10: a failed arm or sleep barrier flushes the installed
    ///   anchor only after a `pfctl` load that was accepted or never answered.
    ///   A failure before that load, or a load pfctl rejected, leaves the
    ///   previous rules in the kernel. `/killswitch/health` omits `live` when
    ///   pfctl does not answer, and reports down only when a second read
    ///   agrees. A 4.52.7 daemon still drops a live ruleset on `pfctl -nf`
    ///   failure and treats one unread health sample as "not filtering".
    /// - 4.52.10 → 4.52.11: one protected-DNS server-count cap (32) for save,
    ///   load and write; enable refuses over-cap lists before any change (MAC-
    ///   DNS-SNAPSHOT-OVER-8).
    /// - 4.52.11 → 4.52.12: the watchdog releases a bootstrap-only block whose
    ///   recorded app owner died before committing the tunnel (MAC-ORPHAN-
    ///   BOOTSTRAP-PF).
    /// - 4.52.12 → 4.52.13: update-failure and unreadable-ledger emergency
    ///   release restore a saved dead-loopback DNS snapshot and apply the
    ///   secondary AI sinkhole after clearing PF intent (same class as a
    ///   crash/hang release). Previously `releaseInstalledBlock` alone left
    ///   DNS on 127.0.0.1 and skipped SelectiveFailOpen.
    /// - 4.52.13 → 4.52.14: DNS writes refuse another preferences
    ///   writer's lock promptly so helper requests and recovery can continue.
    /// - 4.52.14 → 4.52.15: DNS restore and service handoff retry
    ///   Apply before retiring originals already committed to disk.
    /// - 4.52.15 → 4.52.16: Automatic failed commits and orphaned bootstrap releases preserve the secondary AI hold after opening general traffic.
    /// - 4.52.16 → 4.52.17: exhausted App recovery has an AI-preserving release intent.
    /// - 4.52.17 → 4.52.18: resolved update retirement keeps its active
    ///   receipt until executor-job cleanup succeeds, preserving retry ownership.
    /// - 4.52.18 → 4.52.19: silent upgrade copies a regular file from a
    ///   non-blocking fd and does not hold the update lock across that copy.
    ///   Stale-core signals re-check path and uid. The installed update floor
    ///   is the bytes read before and after the signature check. A `pfctl -X`
    ///   that leaves the token listed keeps the record. A new physical NIC
    ///   reloads the LAN DNS block without flushing states. Protected DNS
    ///   status follows `serviceID`.
    /// - 4.52.19 → 4.52.20: selective recovery holds dedicated DashScope/Qwen
    ///   model API namespaces while general Alibaba Cloud remains available.
    /// - 4.52.20 → 4.52.21: selective AI blackhole routes include Darwin
    ///   required loopback gateways; native dry-run regression checks routing messages.
    /// - 4.52.22 → 4.52.23: pending-update automatic failure release retains the AI hold.
    /// - 4.52.27 → 4.52.28: the desktop update contract may name an optional
    ///   sing-box digest. The helper must be rebuilt to accept that field.
    /// - 4.52.28 → 4.52.29: a Protected Offline update recovers fail-open. The
    ///   successor helper releases PF at launch with the Core stopped, so an
    ///   observed Unprotected state now satisfies a Protected Offline
    ///   recovery and commit; Connected still requires Connected. The
    ///   secondary AI hold on that standard release is unchanged.
    /// - 4.52.29 → 4.52.30: `--emergency-disarm` and its ledger-less fallback
    ///   release PF even when a stale core survives SIGKILL. A failed daemon
    ///   startup restores saved DNS after `releasePersistedBlock`, which still
    ///   applies the secondary AI hold. Explicit emergency disarm still
    ///   removes that hold. Runtime inputs and package paths open with
    ///   `O_NONBLOCK` so a swapped-in FIFO is refused instead of hanging.
    /// - 4.52.30 → 4.52.31: selective cleanup removes a pre-receipt sinkhole
    ///   resolver (exact Tono body, no receipt) and apply never records one
    ///   as the user's original, so a leftover cannot fail the DNS audit.
    /// - 4.52.31 → 4.52.32: removal and `--emergency-reset` keep the helper
    ///   (PF still released) when owned DNS was not restored, so its DNS
    ///   recovery retries. An explicit selective-layer removal is recorded as
    ///   pending until it finishes and a restarted helper finishes it.
    /// - 4.52.32 → 4.52.33: selective cleanup reads each Anthropic prefix
    ///   back first and keeps a route for that exact prefix that is not a
    ///   blackhole (someone else's), instead of deleting it by destination.
    /// - 4.52.33 → 4.52.34: app-removal cleanup keeps the helper (PF still
    ///   released, DNS restored) while a stale Core survives SIGKILL, so the
    ///   next removal check retries the stop.
    /// - 4.52.34 → 4.52.35: a selective cleanup that cannot restore a resolver
    ///   or finish a route delete keeps the removal pending ("releasing")
    ///   instead of recording it as released, so start and the watchdog retry it.
    /// - 4.52.35 → 4.52.36: app-removal cleanup keeps the helper (PF released,
    ///   DNS restored) until every AI sinkhole resolver and blackhole route is
    ///   proven absent, read from the system rather than the recovery record
    ///   (unreadable counts as present), and retries that removal itself.
    /// - 4.52.36 → 4.52.37: with a tunnel up, PF passes IGMP (`allow-opts`:
    ///   its Router Alert option is otherwise dropped) and outbound link-local
    ///   and administratively scoped IPv4 multicast and the limited broadcast,
    ///   so mDNS and SSDP discovery survive an IGMP-snooping network.
    /// - 4.52.37 → 4.52.38: the outbound loopback, LAN and link-local PF
    ///   passes keep no state, so a TCP connection that predates the arm (or
    ///   whose state a flush removed) is no longer dropped by the final block.
    /// - 4.52.38 → 4.52.39: a committed session whose recorded app owner died
    ///   is released, with the AI hold kept, once its exit has stayed
    ///   unreachable for about a minute while the Mac has an uplink
    ///   (MAC-ORPHAN-TUNNEL-SESSION, #1269).
    /// - 4.52.39 → 4.52.40: an app owner that died while PF holds a block is
    ///   relaunched by the helper, at most twice about 30 s apart, through
    ///   the user's Launch Services; the relaunched app resumes the route
    ///   itself (MAC-ORPHAN-OWNER-RELAUNCH).
    /// - 4.52.40 → 4.52.41: Core replacement launches the root-owned config
    ///   snapshot validated before stopping, never a second user-file copy.
    /// - 4.52.41 → 4.52.42: failed update-store startup reads protection intent
    ///   only under the root update lock; blocked consumed attempts allow repair.
    /// - 4.52.42 → 4.52.43: normal Quit retains the narrow AI recovery floor;
    ///   explicit Restore fully removes it, with authenticated floor readback.
    /// - 4.52.43 → 4.52.44: `/dns/enable` resolves the named service only
    ///   among the current Network Location's services, preferring the
    ///   primary service ID; an ambiguous name refuses (R3-O5). While a
    ///   legacy name-only snapshot is on disk, enable keeps the old lookup.
    /// - 4.52.44 → 4.52.45: armed without a tunnel, the control-plane permit is
    ///   the compiled Tono relays (`ControlPlaneRelays`, TCP 2053, the
    ///   interactive user only) instead of the API host's Cloudflare anycast
    ///   addresses, which are never permitted; connected, none. A tunnel arm
    ///   spares a relay address the Core still dials as its exit from the
    ///   targeted state kill, and `/killswitch/status` reports `tunnelArmed`
    ///   (H1-F5, decision 086).
    /// - 4.52.45 → 4.52.46: the idle loop's 10 s protection check runs on the
    ///   monotonic clock, so a wall clock set back no longer holds the
    ///   core-down release, the orphaned-session releases and PF supervision
    ///   for the length of the step (MAC-HELPER-WATCHDOG-WALLCLOCK).
    /// - 4.52.46 → 4.52.47: a third Tono API relay, `154.84.56.196:2053`
    ///   (another provider than the DMIT pair, decision 089), joins
    ///   `ControlPlaneRelays`, so armed without a tunnel PF admits it like the
    ///   other two (TCP 2053, the interactive user only).
    /// - 4.52.47 → 4.52.48: the `networksetup` fallback of the DNS manager
    ///   runs under the same 15 s deadline as `pfctl` instead of being waited
    ///   on without limit on the single request/watchdog thread
    ///   (MAC-HELPER-NETWORKSETUP-UNBOUNDED), and every bounded helper
    ///   command's deadline now starts before its launch: a launch that stalls
    ///   before returning a PID fails at the deadline and a child that starts
    ///   late is terminated (#1542 review F1).
    /// - 4.52.48 → 4.52.49: the arm request gained optional
    ///   `allowLocalNetworkDevices` (D7, JSON boolean only). Absent means off: while a tunnel is
    ///   up the anchor renders no `tono-lan`, `tono-linklocal`,
    ///   `tono-multicast` or `tono-ssdp` pass. True renders the 4.52.48 rules.
    ///   The app sends the field only when the setting is on, so an older
    ///   daemon never sees it unless the user turned it on. Off also drops
    ///   root's reviewed-bundle web ports to local ranges (`tono-bundle-local`).
    ///   The arm reply echoes `allowLocalNetworkDevices`; the app treats a
    ///   reply without it as a helper too old for the setting. A failed
    ///   re-arm of the live session never releases; a failed on → off
    ///   tightening installs block-all or stops the Core (protected fault,
    ///   `KILLSWITCH_LOCAL_NETWORK_FAULT[_STOP_CORE]`). While that fault is
    ///   held, no failed arm releases, whatever its tunnel, and an
    ///   abandoned prompt-free helper upgrade does not disarm it.
    /// - 4.52.49 → 4.52.50: preemptive Restore internet. The daemon installs
    ///   a separate release job (`com.raydocs.tono.release`, socket
    ///   `/var/run/tono-release.sock`) from its own executable. A release runs
    ///   in a new session-leader worker under the machine lock
    ///   `/Library/Application Support/Tono/release.lock`, records itself in
    ///   `release-state.json` before any effect, boots out and kills the old
    ///   writers, cleans up, and answers restored/partial/unknown per
    ///   component. The daemon gained `POST /session/admit` and the optional
    ///   `X-Tono-Generation` header: an effect from an earlier session is
    ///   refused (`STALE_GENERATION`), and a protective request on a
    ///   released machine is admitted under the lock first
    ///   (`RELEASE_IN_PROGRESS`, `RELEASE_UNFINISHED`).
    /// - 4.52.50 → 4.52.51: release review fixes. A component is settled
    ///   only with terminal evidence (writers and Tono command children
    ///   ended and confirmed gone, quarantine read back from launchd, stored
    ///   DNS clean); unretired workers are carried forward, and admission
    ///   needs every release session empty. `POST /session/admit` takes
    ///   `{"expectedGeneration": G}` from the new `GET /session/status` and
    ///   swaps it under the lock; nothing is admitted implicitly
    ///   (`SESSION_NOT_ADMITTED`), and release-direction requests must name
    ///   the current generation. The release job puts a booted-out daemon
    ///   back after a worker crash, and the emergency commands take the
    ///   release lock when it is free.
    /// - 4.52.51 → 4.52.52: PF `tono-dhcp` (limited-broadcast DHCP) and
    ///   `tono-ndp` (neighbor discovery) render in every armed ruleset, not
    ///   only with a tunnel. After a Wi-Fi switch the Mac is in the no-tunnel
    ///   bootstrap or preserve ruleset while it reconnects, and with no DHCP
    ///   pass it could not get a lease on the new network. Same two permits,
    ///   same text; the rules that need a tunnel or a setting are unchanged.
    /// - 4.52.52 → 4.52.53: without a tunnel the `tono-ndp` passes render
    ///   `no state` in both directions (Apple PF keys ICMPv6 state without the
    ///   type, so a state from an inbound router advertisement could admit an
    ///   Echo Request). The tunneled rule is unchanged.
    /// - 4.52.53 → 4.52.54: `--emergency-reset` keeps the helper, and prints
    ///   what is left, while the AI-service layer (resolver sinkhole, blackhole
    ///   routes) is not proven gone, as it already did for a DNS restore failure.
    /// - 4.52.54 → 4.52.55: three-tier graph admission is shared with the
    ///   helper; execution refuses until generation-bound strict lifecycle
    ///   ownership is installed. Stable release behavior is unchanged.
    /// - 4.52.55 → 4.52.56: graph v2 routes unmatched supported ordinary
    ///   traffic DIRECT, with protected Home/cloud matches and fixed DNS
    ///   taking priority. Old unknown-reject helpers cannot admit this graph.
    /// - 4.52.56 → 4.52.57: exact three-tier admission accepts its DIRECT
    ///   final and rechecks protected Home CIDRs after ordinary resolution.
    ///   Stable still requires the cloud final.
    /// - 4.52.57 → 4.52.58: the release check reads an unreaped zombie as
    ///   gone, and a process whose executable path is unreadable no longer
    ///   holds every component busy when the kernel shows it is neither root
    ///   nor platform code, so a user's app updated while it runs cannot
    ///   block Connect. Root and platform processes stay unidentified.
    /// - 4.52.58 → 4.52.59: owned-runtime admission and runtime binding accept
    ///   a third mode, `ai-home` (the exact AI Home graph: AI on Home, the
    ///   rest DIRECT). It binds non-strict: no strict intent is recorded, so
    ///   quit and failure release ordinary traffic, and it cannot replace a
    ///   strict three-tier session. Stable and three-tier are unchanged.
    /// - 4.52.59 → 4.52.60: the arm request gained optional `aiHomeScoped`
    ///   (JSON boolean only; absent means off). On renders the AI Home anchor
    ///   (decision 130): lo0 and TUN passes, then one block of the AI Home
    ///   graph's Home prefixes (`tono-ai-home`) on every other interface, and
    ///   no whole-host catch-all, so ordinary traffic is not filtered. It is
    ///   persisted, kept by heal and the sleep/wake barrier, and overridden by
    ///   strict intent. The reply echoes `aiHomeScoped` as rendered. Quit,
    ///   Core death and Restore internet release as before (AI hold kept on
    ///   quit and failure). An older daemon refuses the unknown field.
    /// - 4.52.60 → 4.52.61: before the core starts (and after a sync stop),
    ///   the helper binds each loopback port the config needs the way the core
    ///   would. A port another program holds refuses the start with
    ///   `CORE_PORT_IN_USE` and a fixed message naming the port, transport and
    ///   holding process, instead of the core exiting with a bare status.
    /// - 4.52.61 → 4.52.62: the AI Home and three-tier runtime contract admits
    ///   a Home SOCKS server given as an ordinary public DNS name (provider
    ///   gateways such as `isp.decodo.com`), not only a public IPv4 literal.
    ///   An older daemon refuses such a runtime at bind.
    /// - 4.52.62 → 4.52.63: the generated AI Home suffix list gains
    ///   `ampcode.com` and the sign-in, API and product hosts audited with it
    ///   (Amp's WorkOS script, Cursor, Copilot, Kiro, Windsurf, JetBrains AI,
    ///   Hark and others; 194 entries). An older daemon would route them DIRECT.
    /// - 4.52.67 → 4.52.68: the generated three-tier contract now carries the
    ///   shared anti-leak rows (DoT 853, STUN including IPv6, overseas UDP,
    ///   Home aux, and X suffixes with `grok.x.com` still on Home). An older
    ///   daemon keeps the previous graph.
    /// - 4.52.68 → 4.52.69: the AI Home graph pairs each Home TCP route with
    ///   its UDP reject, and its DNS matches three-tier apart from the mode's
    ///   tags. An older daemon keeps the previous AI Home graph.
    /// - 4.52.69 → 4.52.70: Three-tier always passes the shared LAN set,
    ///   including 100.64/10, even while fail-closed; LAN DNS stays blocked.
    /// - 4.52.70 → 4.52.71: the compiled Tono API relays are Westwood
    ///   `179.253.244.3:2053` (moved from the blocked `179.253.233.220`) and
    ///   Mesa `179.255.154.17:2053`; the Arosscloud relay is dropped. Armed
    ///   without a tunnel, PF admits exactly these two (TCP 2053, interactive
    ///   user only). An older daemon keeps the old three-address permit.
    /// - 4.52.71 → 4.52.72: remove mainland `dashscope.aliyuncs.com` from
    ///   `SelectiveFailOpen` and `ThreeTierRoutingContract` (keeping
    ///   `dashscope-intl.aliyuncs.com`, `dashscope-us.aliyuncs.com`, and
    ///   `maas.aliyuncs.com` protected on Home/overseas).
    /// - 4.52.72 → 4.52.73: extend signed session direct grants with custom
    ///   non-DNS TCP ports in `sessionDirectEndpoints` and signed all-non-DNS-TCP
    ///   IPv4 grants in `sessionDirectTCPAddresses`, while rejecting protected
    ///   destinations in helper validation.
    /// - 4.52.73 → 4.52.74: update executor ends a hung initiating App after
    ///   the 30 s wait and logs executor failures.
    /// - 4.52.74 → 4.52.75: update executor failure release installs the
    ///   secondary AI hold only when owed (decision 125), never on an
    ///   Unprotected or explicitly restored Mac.
    /// - 4.52.75 → 4.52.76: update retirement after verified Disconnect accepts
    ///   a manually installed signed Tono.app whose sealed releaseSequence is
    ///   at least the attempt's target sequence while root helper/core binaries
    ///   still match the expected hashes.
    /// - 4.52.76 → 4.52.77: failed-update AI-hold accounting treats a non-zero
    ///   PF status query as unreadable instead of inactive, preserving the hold
    ///   when PF remains active but cannot be queried.
    /// - 4.52.77 → 4.52.78: `CoreManager` tracks `syncRecoveryEligible` across a
    ///   mid-launch `/core/sync` failure after stopping the previous Core, so a
    ///   subsequent validated rollback `/core/sync` can relaunch instead of being
    ///   refused as stopped; launch success, explicit `/core/stop`, and
    ///   `/core/start` clear it.
    /// - 4.52.78 → 4.52.79: `SocketServer` preserves `strictProof` across a 30 s
    ///   grace window between `/session/bind-runtime` and `/core/start` while
    ///   still expiring immediately if Core stops after running, and `/core/start`
    ///   re-derives `StrictRuntimeProof` from the admitted root snapshot when
    ///   strict intent is active and `strictProof` is missing.
    /// - 4.52.79 → 4.52.80: Admit node-side residential `"Tono-Home-Residential"`
    ///   `selector` + paired `"Tono-Home-<ExitBase>"` VLESS TCP outbounds (without
    ///   `detour`, distinct `h:` UUID, and exact host/port/TLS/flow pairing with
    ///   `"Tono-Exit"` VLESS exits) across Three-Tier, AI Home, and Stable
    ///   runtime validation; gate `X-Tono-Accept: ..., node-home` on this floor.
    static let current = "4.52.80"
    static let nodeHomeMinimumVersion = "4.52.80"

    static func supportsNodeHome(_ version: String?) -> Bool {
        guard let version else { return false }
        let raw = version.split(separator: ".", omittingEmptySubsequences: false)
        guard raw.count == 3 else { return false }
        let parts = raw.compactMap { component -> Int? in
            guard !component.isEmpty,
                  component.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) }) else {
                return nil
            }
            return Int(component)
        }
        guard parts.count == 3 else { return false }
        return (parts[0], parts[1], parts[2]) >= (4, 52, 80)
    }
}

/// The root helper and generated Mihomo runtime must agree on one DNS
/// endpoint. A loopback listener is deliberate: macOS associates DNS servers
/// configured on a network service with that physical interface, so pointing
/// Wi-Fi at a TUN-only address can still send scoped DNS packets out through
/// Wi-Fi. Loopback is unambiguous and remains inside the host.
nonisolated enum ProtectedDNSContract {
    static let server = "127.0.0.1"
    static let port = 53
    static let listener = "\(server):\(port)"
}
