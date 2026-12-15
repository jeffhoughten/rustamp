# CLAUDE.md

Context for working on RustAmp. Read this before changing anything.

## What this is

A headless Plex music player: a Rust daemon that plays audio on the machine
it runs on, serves a web UI for control, and implements enough of the Plex
Companion protocol to appear as a playback target in the Plex/Plexamp phone
apps. It also answers Plex's GDM discovery, so Plex servers and Home
Assistant list it, and speaks SlimProto, so Music Assistant can drive it. Targets Raspberry Pi (32- and 64-bit), Linux x86-64, Windows
(x64/ARM64) and macOS.

Everything currently works: claim-code auth, library browsing (by artist,
album or song title), search, queue playback with prefetch, transport
controls, queue editing, shuffle and repeat, playback reporting to the
server, transcode fallback for codecs Symphonia can't decode, two-way
sync with the phone app, internet radio from radio-browser.info, and
playback driven by Music Assistant.

## Layout

- `src/main.rs` — everything except audio output: config, Plex API,
  player thread, web server, and the front end as one `INDEX_HTML` string
  constant.
- `src/audio.rs` — output backends behind the `AudioOut` trait.
- `src/gdm.rs` — Plex's GDM discovery, both directions.
- `src/slim.rs` — SlimProto, for Music Assistant.
- `tools/lms_stub.py` — a stand-in SlimProto server, for testing `slim.rs`
  without Music Assistant running.

`main.rs` is large and the embedded HTML/CSS/JS makes it larger. Splitting
it into modules (`plex`, `player`, `web`, `companion`) and moving the front
end into `static/` served via `include_str!` would be welcome, but do it as
its own change, not mixed into a feature.

## Decisions that must not be undone

Each of these cost real debugging. They look arbitrary; they aren't.

1. **Linux uses the ALSA C API directly, not cpal.** On 32-bit ARM, cpal's
   stream setup segfaults inside `alsa::pcm::Status::get_htstamp`, which it
   calls unconditionally. Verified on a Pi 2B across several cpal/alsa
   versions and on both native and cross builds. Non-Linux platforms use
   cpal, which is fine there.

2. **Playback always runs from a server-side Plex play queue**, even when
   started from the web UI (`create_play_queue`). Plex controllers inspect
   a player's queue when you open the browse view, and *stop the player* if
   its timeline reports no `playQueueID`. Do not "simplify" GUI playback to
   a local-only list.

3. **`refreshPlayQueue` fetches without `own=1`.** That flag claims queue
   ownership and can retire the queue we're playing, producing 404s on
   subsequent edits.

4. **The ALSA buffer is capped at ~250 ms, and pending audio is discarded
   on pause/seek/skip.** Without this, controls lag ~5 seconds while queued
   audio drains. `pause_now` rewinds the decoder by however much was
   discarded so resuming doesn't skip.

5. **Prefetch stays exactly one track ahead** — at most two tracks in
   memory. The prefetcher exits when a newer queue serial appears.

6. **Track downloads retry once with freshly fetched metadata on 404.**
   Plex part keys embed a version that goes stale when the server
   re-analyzes a file. A *truncated* body retries the same URL instead:
   the key was fine, the connection died.

7. **Output format is negotiated, not assumed.** `audio::open` returns the
   format it actually got; the player resamples when it differs. WASAPI
   shared mode usually only accepts the device's mix format.

8. **Every play queue mutation is followed by a read-back with `window=`.**
   PMS answers with a 21-item window and *ignores* `window` on the
   POST/PUT/DELETE that change a queue — only a plain GET honours it.
   Without the read-back a long album silently stops after 21 tracks.
   Note PMS caps what a client may see regardless: album-sized queues come
   back complete, a 290-track artist queue returns 200, a 2700-track one
   returns 700–900. Verified against PMS 1.43.4.

9. **The transcode request needs two things that look removable.** It needs
   the header `X-Plex-Client-Profile-Name: Generic`, because
   `X-Plex-Client-Profile-Extra` only *adds* targets to a base profile and
   PMS ships none for a product it has never heard of — without it you get
   400 "unable to find a matching profile". And it needs a `decision` call
   before `start.mp3`, sharing the same session and identical parameters,
   or PMS denies access to "a session lacking decision". Skipping the
   decision fails *intermittently* — the first transcode after a restart
   usually works and later ones 400, and a session can be killed mid-stream
   — which makes the omission look harmless. Sessions also stay open until
   explicitly stopped.

10. **Shuffle mode and Shuffle Play are different features.** Shuffle mode
    is player-side: the queue keeps its order and the player picks the next
    track at random, playing every track once before repeating any. The
    Shuffle buttons on albums/artists and "Shuffle everything" instead ask
    PMS to build a queue that is already shuffled, so the phone's "up next"
    shows the real order. Do not try to implement shuffle mode by
    reordering the queue: PMS has no way to reorder one in place
    (`/playQueues/{id}/shuffle` is a music-provider endpoint that 404s on a
    local server), and a local reorder would desync the phone's view.

11. **Plex's repeat vocabulary is 0 off, 1 *this track*, 2 *the queue*.**
    Not the 1-is-all ordering that gets quoted around. Checked against
    Plexamp; getting it backwards silently swaps the two modes.

12. **Flat listings sort with `sort=title`, not `sort=titleSort`.** The
    latter is what Plex's own UIs use, but it comes back in an order that
    is not alphabetical by anything we display, which looks broken in an
    A–Z list.

13. **`playMedia` arrives in three shapes and all three are load-bearing.**
    A `containerKey` naming an existing `/playQueues/…` (adopt that queue),
    a `uri` naming a source to build a queue *from* (e.g.
    `server://<machine>/com.plexapp.plugins.library/library/metadata/6609/children`),
    or a bare `key` for a single item. The `uri` form is how the phone
    starts playback when the player is idle; without it the phone reports
    "Can't start playback", and — because it then has no queue on us — it
    falls back to sending single items, which looks like adding a track
    silently replacing the queue. Related: **the phone sends the literal
    string `"undefined"`** for parameters it has no value for, so an absent
    `uri` arrives as `uri=undefined`, not as a missing key. Treat it as
    absent.

14. **A queue edit keeps the queue where it already lives.**
    `apply_queue_edit` takes the machine/address/port from the *current*
    queue, not from our configured server. A queue the phone created can be
    on a different address (it addresses the server by a `plex.direct`
    HTTPS name), and rewriting the timeline to point at ours means the
    controller can no longer reconcile its queue — which per decision 2
    makes it stop the player. Only fall back to `local_queue_info()` when
    there is no queue yet.

15. **Internet radio is a separate mode, not a queue entry.** A station
    lives in `PlayerStatus::radio`, deliberately apart from `state` and the
    queue. `status.state` stays `stopped` while one plays, and there is no
    Plex play queue for a station and no way to build one.

    What a *controller* sees is a narrower question, answered by decision
    17: `build_timeline_xml` reports a station as playback only to a
    controller that asked for inline metadata. Everything else still sees
    `stopped`. Do not make radio flow through `state` or the queue to get
    there — the web UI, the prefetcher and the PMS reporter all read those.

16. **The radio reader is forward-only and its buffer is bounded.**
    `rodio::Decoder::new` requires `Read + Seek`, which a live stream cannot
    honour; measured against a real capture, Symphonia attempts *zero* seeks
    on MP3 and AAC, so `RadioReader` answers `Current(0)`/`Start(pos)` and
    returns `Unsupported` for everything else. The buffer is capped at
    512 KB and **drops its oldest audio** when the player falls behind: a
    stream never ends, so anything that blocks the downloader or grows
    without limit eventually takes the process with it. Pause discards the
    device buffer and lets the stream run on, so resuming rejoins near live
    rather than replaying a backlog. Decision 4's rewind is deliberately
    *not* applied here: a stream has no earlier position to go back to. A
    stall deadline ends a dead stream instead of wedging the transport
    controls.

17. **A station reaches Plex as inline timeline metadata, gated on
    `includeMetadata=1`.** Controllers poll
    `/player/timeline/poll?includeMetadata=1`; given that flag, a `<Track>`
    nested in `<Timeline>` is what they display, *instead of* looking up a
    `ratingKey` on the server. That is the only channel a station has, since
    it has no `ratingKey` to be looked up. Four parts of this are
    load-bearing:

    - **The gate.** Without `includeMetadata=1` the station is not reported
      at all and the timeline still says `stopped`. A controller that cannot
      render what we describe has no business being told we are playing, and
      this keeps decision 2's blast radius down to controllers that can.
    - **`Track`, `Media` and `Part` must all be present, and `Part` needs at
      least one attribute.** The controller maps over `Media` and `Part`
      unconditionally and reads `Part`'s attributes without checking they
      exist, so a thinner element throws while it parses the poll. That
      loses the *whole* timeline, not just the artwork, which reads as the
      player having died rather than as bad metadata.
    - **`playQueueItemID` on the `<Track>` is the adoption gate.** A
      controller swaps in new metadata only when that id differs from the
      one it is showing; with a fixed id it keeps displaying the previous
      track forever. So `RadioNow::item_id` advances on each *new* ICY
      title and not otherwise — ICY repeats the same title on every
      metadata interval, and bumping on each would have the controller
      re-adopt several times a second.
    - **The thumb must be an absolute URL.** A value that does not start
      with `http` is treated as a path on the Plex server, where a station
      logo does not exist. An absolute one is passed to the server's photo
      transcoder as its `url=` parameter, which fetches and resizes it
      — verified against PMS 1.43.5 with a real station logo. This needs
      `machineIdentifier` on the timeline, because artwork resolves against
      whichever device that names.

    Still no `playQueueID`, per decision 15. Plexamp's own player reports
    this same shape — machine fields, inline metadata, no queue — for
    offline playback, so it is a shape controllers expect.

    What this does **not** do is reach the server's dashboard, other
    people's clients, or scrobbling. Those read `/:/timeline`, whose fields
    are all identifiers into a library (`ratingKey`, `key`), with nowhere to
    put a title or an image. There is no way to publish a station there.

18. **User choices live in `settings.json`, not in `config.json`.** The
    config file holds credentials, is read before anything else runs, and is
    rewritten by the claim flow; settings are written whenever the user
    changes something. Keeping them apart means a damaged settings file
    costs the user their choices and nothing else — the player still
    starts, and `load_settings` says so on stderr and leaves the file alone
    rather than overwriting it, so it can be recovered.

    `save_settings` writes a temporary file and renames it over the real
    one. A Pi loses power mid-write sooner or later, and `fs::write` onto
    the live file would leave a truncated one. The rename replaces an
    existing file on every target, Windows included — checked, because
    POSIX rename semantics are not a given there.

    Every field is `#[serde(default)]`, so a file from an older build loads
    and a file from a newer one survives a rollback instead of being
    discarded wholesale.

19. **Radio favorites store the whole station record, not the uuid.**
    radio-browser is a third party that goes down, rate-limits and drops
    entries, and a favorites list that cannot be drawn or played without it
    would not be worth much. The stored record is also what gets played:
    `radio_play_handler` re-resolves by uuid and falls back to the url it
    was handed, so a favorite keeps working both when the station moves and
    when radio-browser cannot be reached.

    There are **two** ways that lookup fails to produce a url, and the
    fallback has to cover both. It can answer with an empty one, and it can
    not answer at all — a retired uuid 404s, and a host that is down or
    rate-limiting gives nothing. Only the first was handled for a while,
    which is the shape that does not show up in testing: it needs
    radio-browser to be *working* to be reached. The one that happens in
    the field is the second, and it was returning 502 on a favorite whose
    url was sitting in the request. So the lookup is a listen report that
    also offers a url, not a gate on playing. It fails for real only when
    there is no stored url either.

    `/api/radio/favorites/add` takes the record in the request body rather
    than re-fetching it by uuid, so starring a station costs no round trip
    to radio-browser and works from the favorites list itself. Adding one
    that is already saved refreshes the stored copy and moves it to the
    front; its url or logo may have changed since. There is a cap, because
    these handlers answer anyone who can reach the daemon and an unbounded
    list on an SD card is a worse failure than a refusal.

20. **The equaliser is ten fixed octave bands, and the band list is not in
    the settings file.** Only the gains are stored, so a settings file
    cannot ask for a filter the player does not implement, and
    `EqSettings::sanitized` pads, truncates and clamps whatever it is handed
    — a file from another build and a request from anyone who can reach the
    daemon arrive by the same door. NaN is checked for by name: one NaN
    sample entering a biquad stays in its history, so every sample after it
    comes out NaN and the player goes silent until it is restarted.

    Three things about the filters themselves are not free choices:

    - **Direct form I**, because its state is the recent input and output
      rather than an internal accumulator. Dragging a slider replaces the
      coefficients between samples, and this form carries on from where it
      was instead of jumping. Measured: the worst sample-to-sample step
      across a hundred retunes during a 200 Hz tone is 0.07, against 0.03
      for the tone itself.
    - **A band that is flat, or that the output rate cannot carry, becomes
      a pass-through section rather than coefficients.** A peaking section
      at 0 dB cancels in exact arithmetic but not in f32, so it would add
      rounding noise to a band nobody touched; and near Nyquist such a
      section degenerates — sin(w0) goes to zero, the poles land on the unit
      circle and it rings. The section stays in the chain either way, so the
      sliders do not depend on the device and a band moved off zero already
      has the signal in its history. AAC+ radio decodes at 22050 Hz, where
      the top band has nowhere to sit.
    - **Volume is applied after the equaliser**, so how loud the player is
      set does not change what the curve does, and the clamp stays last.
      Ten bands at +12 dB put a square wave about 9x over full scale, which
      is what the preamp is for; the clamp is what stops it being worse.

    Q is 1.414, which is 2^(N/2)/(2^N - 1) for bands one octave apart.
    Lower and neighbouring bands pull on each other; higher and the dips
    between them ring.

21. **Listings are cut twice, and the keep-lists are load-bearing.** PMS
    sends a great deal the page never draws. Measured on a 3473-track
    library: the songs listing is 3.85 MB raw, and what the list actually
    renders is 0.40 MB. On a weak wireless link that difference *is* the
    web UI's speed, so `cached_listing` takes both cuts.

    - **`excludeFields`** stops PMS sending what it can leave out, which is
      the only cut that also saves the hop *into* the player — 3.85 MB to
      1.97 MB, before it crosses the network a second time. Note that
      `excludeElements` is a different lever and will *not* drop `Image`,
      which is 35% of what survives the first cut; don't reach for it
      expecting otherwise.
    - **`project_listing`** then keeps only the fields the view draws, per
      endpoint. It caches what it sends rather than what PMS sent, so the
      parse is paid once per listing, not once per view.

    The keep-lists fail quietly in one direction: read a field in the page
    that is not in the matching list and it arrives `undefined`, which draws
    as a blank label rather than an error. Each list names its reader in a
    comment for that reason. `project_listing` returning None falls back to
    PMS's bytes untouched — an oversized listing beats a library that will
    not open.

22. **The output meter is published apart from the status, and measured at
    the very end of the chain.** Levels change about twenty times a second.
    `generation` wakes every companion long-poll at once, so putting them in
    `PlayerStatus` would have every Plex controller on the LAN re-polling at
    that rate to collect something none of them can draw. `Levels` is a
    handful of atomics with its own endpoint, `/api/levels`, and the page
    reads it on its own timer — self-scheduling rather than `setInterval`,
    because a fixed timer stacks requests on a weak link and the browser's
    ~6 connections per host are already shared with the artwork loader.

    Four things here are not free choices:

    - **Metered after the equaliser, after the volume, and after the
      clamp**, so a flat meter means silence reaching the device rather
      than a signal the fader is holding down. The clip count is the one
      exception: it is taken *before* the clamp, the only place the
      overflow still exists. Ten bands at +12 dB put a square wave about
      9x over full scale and the clamp hides every bit of it, so without
      the count the only symptom of too much preamp is that it sounds bad.
    - **Nothing zeroes the values when playback stops** — the loop simply
      stops writing them. A frame carries the time it was written and stops
      being believed after 300 ms, which covers pause, stop, the gap
      between tracks and a wedged device with one mechanism. That timestamp
      cannot use zero to mean "never written": zero is also what a frame
      published inside the first millisecond stores, and then a meter that
      is running reads as one that never started.
    - **Peak holds with `>=`, not `>`.** Instant attack and a 1.2 s
      release, so a transient is still on screen at the next poll whatever
      rate the page polls at — and a buffer whose peak merely *ties* the
      one being held must not start the decay, or a signal pinned at full
      scale reads 0.96 and wanders instead of sitting at 1.
    - **Non-finite values are caught on the way out.** One NaN sample stays
      in the smoother for good, and serde writes f32 NaN as JSON `null`,
      which the page draws as a blank meter with nothing to say why. Same
      hazard as the equaliser's NaN check, a different door.

    The scale belongs to the page, not the daemon: `/api/levels` reports
    linear amplitude. See decision 23 for what the page does with it.

    One knock-on. The queue and equaliser drawers stopped at the top of the
    transport bar from a hardcoded offset — two of them, one per breakpoint
    — and the bar's height has now changed twice. They follow `--np-h`,
    which a `ResizeObserver` keeps in step with the bar's real height,
    rather than numbers to keep correct by hand.

23. **The meter is drawn on the now playing view, not in the transport bar,
    and it is polled only while something is drawing it.** It began as two
    small bars beside the transport controls, where it was too small to say
    anything and read as an ornament on a strip of buttons. It is now a
    rolling stereo envelope: left above a centre line, right below, newest
    column at the right edge, about fifteen seconds of history, built from
    the same `/api/levels` frames.

    - **It lives outside the block `renderNowPlaying()` rewrites.** That
      function replaces the view's `innerHTML` whenever the track changes,
      which would throw the trace and the canvas away with it. `#npvu` is
      its own element after `#npv`, shown and hidden with the same flag.
    - **The history is the page's, not the daemon's.** `Levels` stays a
      handful of current values; what the daemon publishes does not grow
      because the page wants to draw a trace.
    - **Polled only when the now playing view or the equaliser drawer is
      open.** Eleven requests a second is real traffic on the link decision
      21 is about, and no other view has anywhere to put a level. The bar
      version polled whenever playback was running, including while
      browsing a library, which was most of the time.
    - **Height is amplitude to the 0.7 power, not dB and not linear.**
      Linear spends nearly all its travel in the top few dB and makes quiet
      music look like silence — that is why the bar used 60 dB of travel.
      But over 60 dB a brickwalled rock master sits in the top third and
      the trace draws as a solid slab, which is what sent this to the now
      playing view in the first place. The 0.7 power is close to how
      loudness is heard, and it separates the peak envelope from the RMS
      inside it, which is what makes this read as a waveform. −60 dB still
      rounds up to one pixel, so the usable floor is where it was. Measured
      on the same track: a remastered AC/DC peak-to-RMS of 0 and −19.7 dB
      draws as 100% and 20% of the half-height, against 100% and 67% over
      60 dB.
    - **Peak is drawn as a translucent envelope with the RMS solid inside
      it**, two passes over the history rather than a line per column. Peak
      ticks floating detached above the fill read as noise; filled, they
      are the shape a waveform has.
    - **Clipping is a mark on the columns it happened in**, not only a
      lamp. A lamp says the clamp is cutting *now*; the marks say when it
      started and how long it ran, which is what separates a preamp that is
      a little high from one that is far too high. There is still a lamp,
      and it is in two places — here, and beside the preamp in the
      equaliser drawer, which opens over any view and is usually the cause.
    - **The canvas is sized in device pixels from its CSS box.** A
      one-pixel graticule line drawn into a stretched backing store is a
      grey smudge on a phone. Setting `width`/`height` does not change the
      CSS box, so the `ResizeObserver` that redraws on a resize does not
      feed back on itself.

24. **GDM is how a Plex server learns a player exists, and registering with
    plex.tv is not.** Measured, because the two look interchangeable from
    the outside: with this daemon running and freshly registered, PMS
    1.43.6's `/clients` listed only the one other player on the LAN. Adding
    the GDM responder put it there within ten seconds.

    That list is also what Home Assistant's Plex integration builds its
    `media_player` entities from, so this is what makes the player reach
    Home Assistant at all — and it is what makes the entity *survive* going
    idle. HA's `force_idle` drops a client only when its `player_source` is
    `"session"`, meaning one it noticed because something was streaming. A
    client that is in `/clients` is sourced `"GDM"` or `"PMS"` instead, and
    stays available with nothing playing. That is the difference between
    being able to *start* playback from Home Assistant and only being able
    to control playback that is already running.

    The roadmap called this "UDP broadcast on 32410-32414", which is three
    jobs in one range. What a live Plexamp 4.50.20 and PMS 1.43.6 actually
    do with the same `M-SEARCH * HTTP/1.0` probe:

    - **32412** is answered by players, with `Content-Type:
      plex/media-player`.
    - **32410 and 32414** are answered by servers, with
      `Content-Type: plex/media-server`. Both, with the same body.
    - **32413** answers nothing.

    The reply mirrors Plexamp's field set, order and omissions. It carries
    no `Host` and no `Updated-At` even though the *server* reply has both,
    and it ends on a single CRLF where the server's ends on a blank line.
    PMS accepted the blank-line version too when that was tried, so the
    reason to send what a real player sends is every controller that was
    not tried. The product, version and capability strings come from the
    crate root rather than being repeated in `gdm.rs`: a controller that
    finds us by GDM and then talks Companion must be told the same things
    both ways.

    It answers unicast probes as well as broadcast ones. Plexamp answers
    only broadcast — there is no way to tell from outside whether that is
    its own behaviour or the firewall on the machine it was running on, and
    answering both costs nothing.

    The same probe sent the other way recovers a server whose DHCP lease
    moved, which was a gotcha below and is now handled. Three limits on it,
    each deliberate:

    - **It adopts a server only for the run, and never writes
      `config.json`.** That file is the claim flow's (decision 18).
    - **Only when exactly one candidate answers.** The machine identifier
      that would say which server this player is claimed against lives on
      the server that cannot be reached, so with several on the LAN there
      is nothing to match on, and pointing a player at the wrong library
      beats nothing at all only if you never do it.
    - **Only when the token works there.** Found is not usable; without the
      check, a server that answers GDM and rejects the token is announced
      as a recovery and then fails exactly as before, one step further from
      the real reason.

    The probe goes to 255.255.255.255 *and* to a /24 broadcast derived from
    the local address. The limited broadcast is the correct one and is what
    a Pi uses, but it was measured not to work from a Windows machine with
    virtual adapters, where it leaves by an interface that never reaches the
    LAN while the subnet broadcast was answered at once. Reading a real
    netmask needs a crate; /24 is the assumption, and sending both is why it
    is a safe one.

    Nothing here is on the player thread or in a request path: it is one
    task on a UDP socket.

25. **Music Assistant is reached by SlimProto, not by being a Plex player.**
    Measured, because it looks as though Plex support ought to be enough:
    Music Assistant has no Plex *player* provider at all — Plex there is a
    music source, and its "Plex Connect" plugin runs the other way, putting
    MA's own players into Plexamp. Routing through Home Assistant does not
    work either: MA's "Home Assistant Media Players" provider hands a player
    a stream URL, and HA's Plex `play_media` takes Plex library identifiers.
    So decision 24 does nothing for MA, and this is what does.

    It is radio with someone else steering. The server sends a `strm` command
    carrying a literal HTTP request; we fetch that URL and play the body,
    reporting progress in `STAT`. `RadioStream`, `RadioReader` and
    `fill_samples` are reused unchanged, which is why the equaliser, the
    volume law, the clamp and the output meter all work here without a line
    of their own.

    The authority for what goes on the wire is Music Assistant's own
    `aioslimproto`, read for facts and never copied — the rule this repo
    applies to `reference/*.js`. Lyrion's published reference is the
    starting point and warns of itself: "this documentation is not in sync
    with actual byte length in multiple places". Where they disagree, what
    MA does wins, because MA is who we are talking to.

    Five things on the wire are not free choices, and all five fail in ways
    that do not look like what they are:

    - **The two directions frame differently.** Player to server is
      `opcode(4) length(4)` with the length counting the *payload*; server to
      player is `length(2) opcode(4)` with the length counting the *opcode as
      well*. Both halves look like "length and opcode". Read the server's
      length as payload-only and every frame after the first lands four bytes
      off, which presents as the server sending garbage rather than as a
      framing bug. `an_unknown_opcode_is_skipped_by_its_length` is the test
      that pins it.
    - **`HELO`'s capability text starts at byte 36**, and the 36 bytes before
      it are never read by anything. Shorten them and the server reads the
      capabilities from the middle of the padding.
    - **`STAT` is the event code and then 47 bytes**, not the 53 the reference
      describes. MA slices the first 47 and never looks at the trailing error
      code, so it is not sent; one byte short and it either throws or reads
      every field shifted.
    - **`DeviceID` is 12, "squeezeplay"**, which is what squeezelite reports.
      It is not cosmetic: MA picks a volume curve and a sync deadband from
      it, and an id it does not know becomes "unknown device".
    - **The audio address comes from the `strm` packet, not from the control
      connection.** MA resolves the media host itself and sends the address
      in the packet; a zero there means "the machine you are talking to",
      which is what Lyrion sends and MA does not.

    `CanHTTPS` is deliberately **absent** from the capability string. With it,
    MA hands over https URLs as they are; without it, MA rewrites them to
    http — which is what we want, because its stream server's certificate is
    not one we have any way to check.

    The MAC in `HELO` is the player's *identity* to the server, so it is
    derived from the Plex client identifier rather than being random: a fresh
    one on every start would add another player to MA's list each time.

    **`HELO` has nowhere to put a name, so the server asks for one.** A
    `setd` carrying a single zero byte means "what are you called?", and the
    answer is a `SETD` with the name NUL-terminated under id 0. Ignore the
    question and Music Assistant falls back to the `ModelName` capability,
    which is the same string in every copy of this program — so two of them
    on one network are two identically named players with nothing to tell
    them apart. Checked against `aioslimproto`: the fallback order is the
    `SETD` name, then `ModelName`, then `<device type>: <mac>`.

26. **A SlimProto track must not lose bytes, and must not lose position.**
    Two places where it needs the opposite of what radio needs, for the same
    underlying reason: a station is infinite and a track is not.

    - **The buffer does not drop its oldest audio.** Radio must (decision
      16); a hole punched into the middle of a FLAC is corruption rather than
      a gap. `RadioStream` carries the policy as a flag instead of there
      being a second copy of it, for the reason `fill_samples` is shared: a
      fix made to one copy and not the other is a bug nothing catches. With
      dropping off, staying inside the cap is the *downloader's* job — it
      waits rather than reads when the buffer is full. It cannot be the
      buffer's, because `push` is called from async code and blocking it
      would stall the runtime.
    - **Pause does not discard the device buffer.** This is the third variant
      of decision 4 and the only one that discards nothing. A station
      discards to rejoin live; the queue discards and rewinds the decoder;
      a stream can do neither, so discarding here would silently skip
      whatever was in the device. Letting it drain costs a quarter second of
      late pause and loses nothing — measured: paused at 6842 ms, resumed at
      6882 ms, the 40 ms being the buffer finishing. The underrun that
      follows is recovered by the next write, which already retries its own
      buffer.

    Two reporting details that look like noise and are not:

    - **`buffer_fullness` is written by the player as well as the
      downloader.** A short track finishes downloading in one go, and then
      nothing else would ever revise the value — the server would go on being
      told the buffer is full while the player drains it, which is backwards
      for a number it may be pacing itself by.
    - **`elapsed_ms` is frames written *minus* what the device still holds**,
      so it is what has been heard rather than what has been handed over.
      That is also what makes a local pause legible to the server: the number
      stops advancing, and its progress bar follows instead of drifting.

    The acknowledgements to `strm p` and `strm u` are sent when the command
    *arrives*, not when the audio stops — the difference is the device
    buffer, and the server uses them only to follow its own state.

27. **SlimProto is a third mode, and unlike radio it reaches no Plex
    timeline at all.** `PlayerStatus::slim`, with `state` left `stopped`,
    for exactly the reason a station is kept apart (decision 15): a timeline
    claiming to play with no `playQueueID` makes Plex controllers stop the
    player (decision 2).

    Where a station does get through to a controller as inline metadata
    (decision 17), this does not. SlimProto itself carries the track name to
    a player as *pixels* for a display, and this player has no display — so
    for a long time there was nothing to send. Decision 28 found a name after
    all, in an HTTP header, so this is now a choice rather than an absence:
    a name with no artist, no album and no artwork is thin stuff to spend
    decision 2's blast radius on, and the web UI can show it without
    spending any. Revisit if that header ever carries more.

    **The server's volume applies only while the server is the thing
    playing.** This one was learned the hard way. Music Assistant sends
    `audg` as soon as a player connects — before it has played anything, and
    whether or not it ever will — and mapping that onto the player's own
    volume turned a Plex queue down to 1% the moment the daemon found a
    server on the network. It presented as "no audio", with the progress bar
    still moving and the meter flat, which is exactly the shape of a dead
    audio device; the meter is what says otherwise, since it is taken after
    the volume (decision 22), so flat-but-live means silence was *sent*.
    So `audg` becomes `SlimCmd::Volume`, which every other mode remembers
    and none of them acts on. The player's own level is put back when
    SlimProto stops, so what the server does to its playback does not
    outlive it — and both the switch in and the switch out tell the status,
    because a slider that disagrees with what you hear is worse than one
    that moves by itself.

    **`slim_link` answers a different question from `slim`.** `slim` is set
    only while a track from the server is playing; `slim_link` says whether
    there is a server and whether we are talking to it, which is the prior
    question and the one that is actually hard to answer. It exists because
    the stderr this would otherwise be read from does not survive on the
    hardware this targets: a Buildroot box with no journal and no shell
    keeps none of it, so "is it even connected?" had no answer short of
    guessing. It carries the failure text as well as the flag, because
    "nothing answered discovery" and "the server refused us" need different
    things done about them and look identical from outside. Writing it bumps
    `generation`, which decision 22 warns about — but a connect or a drop is
    seconds-to-minutes apart, not the twenty times a second that kept the
    meter out of the status.

    `SlimCmd` is its own command rather than reusing `Pause`/`Resume`/`Stop`:
    Music Assistant has no idea the Plex queue exists and will happily send a
    pause while the queue is what is playing, which a shared command would
    act on. The web UI's own transport *is* wired through to this mode,
    which is coherent rather than sloppy — pausing locally freezes
    `elapsed_ms`, so the server's view follows.

28. **Music Assistant's track name arrives in an HTTP response header, and
    that is the only place it exists as text.** Four channels were checked
    against MA's own source before settling on this one:

    - **SlimProto itself: no.** The server keeps the metadata and renders it
      to a framebuffer (`grfe`) for a Squeezebox's display. Reading it back
      would be OCR.
    - **In-band ICY (`StreamTitle`): effectively no.** MA can frame it, and
      the request-side gate is one header we could send — but
      `enable_icy_metadata` defaults to `disabled`, is an advanced setting,
      `requires_reload`, and `depends_on` the playback method being
      *continuous*; on the per-item path it additionally requires the item to
      be radio, so a library track never gets it. A feature that needs the
      user to find an advanced setting is not a feature.
    - **MA's websocket API: yes, but.** Long-lived tokens exist (1 year, "for
      external integrations") with a join-code exchange much like Plex's
      claim flow. It would mean a websocket dependency, a second auth flow
      with credentials in `config.json` (decision 18), another persistent
      connection and token expiry — a subsystem, for display text.
    - **The `icy-name` response header: yes, free.** We already parse the
      response head to build the `RESP` frame and were throwing it away.

    What makes the header work is that MA *overrides* it per item:
    `DEFAULT_STREAM_HEADERS` sets `icy-name` to the application name, and the
    per-item path replaces that with the queue item's name. Captured from MA
    2.10.16: `icy-name: CHVRCHES - Violent Delights`. So on a track-by-track
    player each track brings a fresh header, and that capture is also proof
    of *which* path serves us — the flow path would have left it reading
    "Music Assistant".

    Which is the limit to remember: **in continuous mode this degrades to the
    literal string "Music Assistant"**, because one stream then carries many
    tracks and there is no second header. It is one name, not artist/album/
    artwork, and there is no cover art anywhere in this mode.

    The downloader writes it to `SlimStat::title` and the player thread reads
    it, so the player thread stays the only writer of `PlayerStatus::slim`.
    No coordination is needed beyond the lock: the head is parsed before any
    audio is pushed, so by the time playback has prebuffered it is set. It is
    published *after* the prebuffer wait for that reason — `set_slim` runs
    before it, when the name is not there yet.

    `header_value` skips the status line. "HTTP/1.0 200 OK" has no colon, but
    a reason phrase that does would otherwise parse as a header name.

29. **"What is playing" is one derived shape, and the three modes under it
    are untouched.** `PlayerStatus::now_playing()` answers with a
    `NowPlaying` — source, label, title, subtitle, detail, art, position,
    duration, paused, live, seekable — published as `now` in `/api/status`.

    It is **derived on the way out, not stored**. The modes stay the single
    source of truth, because they have to: the prefetcher, the PMS reporter
    and `build_timeline_xml` read `state`, the queue, `radio` and `slim`
    directly, and decisions 15 and 27 turn on a station and a Music Assistant
    stream deliberately *not* appearing in `state`. Storing a fourth copy
    would mean four sets of facts to keep in step and a setter that could
    forget; each of the three already has several setters.

    So this changes nothing a Plex controller sees. It is a view for the
    readers that only want to know what is playing: the web UI, a shell
    script, a Home Assistant REST sensor.

    Four things about it are load-bearing:

    - **The order is who owns the audio device**, not a preference. A
      `SlimCmd::Play` breaks out of the radio loop and radio breaks out of the
      queue, so `slim` is checked first and the queue last. Getting it
      backwards would report a queue that was interrupted ten minutes ago.
    - **A mode that has no duration must say 0 rather than leave it.** The
      page used to fall through to the *queue* track's duration while Music
      Assistant played — nothing clears the queue when the server takes over
      — and drew a stream as `0:00 / 3:45` of whatever Plex had played last.
      `music_assistant_outranks_the_queue_it_interrupted` keeps the queue
      loaded on purpose to pin that.
    - **`paused` means "not sounding", not "the user pressed pause".** It is
      what the transport icon reads, so for the queue it follows `state`
      rather than `paused`: a track stalled waiting for its bytes is neither
      playing nor paused, and the icon must not offer to pause it. `live` is
      the separate question of whether `position_ms` advances between polls,
      which is what lets the page run its own clock forward.
    - **`art` is a reference, not a URL.** The two kinds go through different
      proxies and only one of them can be resized, so the page resolves it at
      the size it is about to draw (`artUrl`). Emitting a finished URL would
      mean picking one size for both the 120px transport bar and the 600px
      view, and decision 21 is about that link.

    Two knock-ons. The cheap `unchanged` poll reply has to carry `now`'s
    position forward by hand, since it is not the full payload and position
    is the one field that moves without bumping `generation`. And the
    transport bar falls back to `label` when `subtitle` is empty: it has no
    kicker of its own, and a station with no ICY title yet and a Music
    Assistant stream whose name is already the title would otherwise not say
    where the audio was coming from.

## Conventions

- Comments explain *why*, not what. The non-obvious constraints above are
  worth a comment at each site; routine code isn't.
- A failure the player thread finds has no request to answer: whatever
  started it got its 200 long ago. `set_notice` puts the message in the
  status for the web UI to show once, keyed by `notice_id`, as well as on
  stderr. Without it a station that cannot decode simply never starts.
- Errors that a user can act on go to stderr with enough detail to act on
  (which device, which URL — redact tokens with `redact()`). Avoid
  per-track or per-request logging; it was removed deliberately once things
  worked. Log failures with `{e:#}` so anyhow prints the source chain —
  "error decoding response body" alone doesn't say which of two very
  different causes it was.
- The web UI is deliberately dependency-free: no framework, no build step,
  no external assets, down to the favicon, which is an inline SVG data URI
  rather than a file or a route (write its colours `%23rrggbb`: a bare `#`
  truncates the URI, and would also close the Rust raw string the page
  lives in). Station artwork obeys this too: it is proxied through
  `/api/radio/icon` rather than loaded from the broadcaster, so the page
  stays on one origin and only the daemon talks to those hosts.
  Pointing an `<img>` straight at a `favicon` URL would tell every station in
  the list who is looking and when. The timeline's `thumb` (decision 17) is
  the one place a broadcaster URL leaves the daemon unproxied, and it still
  obeys the point of the rule: the fetch is done by PMS's photo transcoder,
  not by anyone's browser.
- `err_response` is what the web UI shows the user, so it formats with
  `{e:#}` too. Without the chain, a refused connection arrives as "error
  sending request for url (...)" — which reads as a bug in our request
  rather than a server that moved.
- Anything that asks *what is playing* reads `now` (decision 29), not the
  three modes under it. Reading them directly is how a reader ends up with
  the precedence wrong, or showing a queue that Music Assistant interrupted.
  Reach past it only for something genuinely specific to one mode — a
  rating, lyrics, the queue drawer — and the page marks those by going
  through `nowTrack()`.
- Anything applied per sample belongs in `fill_samples`, which both the
  queue and the radio loop call. They each had their own copy of it, which
  meant volume existed twice; an equaliser or a loudness gain written into
  one loop and not the other would make a station and a library track
  sound different, with nothing to catch it.
- The player thread owns all playback state and is driven by `PlayerCmd`
  over a channel; web handlers never touch it directly. Status flows back
  through `SharedStatus`.
- The player thread never touches the network. Downloads happen in async
  handlers and the prefetcher, which hand finished bytes over. Keep it that
  way: a blocking network read in the audio loop would freeze the transport
  controls along with playback.
- Companion replies are XML, errors included (`plex_err`). A controller that
  gets a bare status with a text body can only report a generic failure, so
  returning `err_response` from a `/player/…` handler both misleads the
  phone and tells us nothing. `err_response` is for the `/api/…` handlers,
  where the web UI surfaces the text in a toast.
- An unimplemented companion command is still acknowledged — a non-Plex
  reply makes controllers report generic failures — but it logs that it did
  nothing, so a missing feature doesn't look like a working one.

## Testing

`cargo test` runs the equaliser tests in `eq_tests`, the meter tests in
`meter_tests`, the GDM tests in `gdm_tests`, the SlimProto tests in
`slim_tests` and `slim_runtime_tests`, and `settings_tests`. The first two
are there for the same reason:
whether a band boosts what it should, or what the meter reads for a given
signal, is a measurement rather than something that can be read off the
code. They drive signals through the real code and check the answer —
`meter_tests` goes through `fill_samples` itself, so the channel binning,
the volume law and the clip count are covered along with the ballistics —
and they need no Plex server and no audio device. A change to the filters
or to the meter should be made to answer to them.

`slim_tests` is there for a third reason: it is a binary protocol whose
published reference is wrong about field lengths by its own admission, so
the lengths and offsets are the thing most likely to be broken by an edit
that looks harmless. The framing asymmetry in decision 25 is the one to
watch — `an_unknown_opcode_is_skipped_by_its_length` fails loudly where a
four-byte error would otherwise present as the server talking nonsense.

`now_tests` covers the derived shape of decision 29. The precedence between
the three modes has to match the order the player thread hands the audio
device over in, and the two modes that report no position are the ones a
reader is most likely to get wrong — from outside they look like ordinary
playback. It is all pure derivation: no network, no audio device.

`settings_tests` compares `Settings::default()` against an empty JSON
object. A derived `Default` gives `false` where a field's serde default is
`true`, and then "no settings file" and "an empty settings file" behave
differently — which nobody would find until a Pi wrote `{}`.

`gdm_tests` is there for a different reason: the reply it checks was copied
from a capture of a live Plexamp, and that capture is not repeatable on
demand — the machine it came from has to be running the app. The tests pin
the field set, the omissions and the terminator so a later edit has to be a
decision rather than a typo, and they also cover the parse going the other
way, where a player reply must not be mistaken for a server. No network and
no audio device: it is all string building.

Everything else is still manual: meaningful tests elsewhere would mean
faking a Plex server, worth doing if you're touching the Plex API layer
much. Checks that catch most regressions:

- Play an album from the web UI; confirm it advances between tracks with
  no gap beyond the expected one.
- Pause/skip/seek and confirm they react within a second.
- Start playback from the web UI, then open the phone app's browse view —
  the player must keep playing (regression test for decision 2).
- Add and remove queue items from both the web UI and the phone; both
  views should agree.
- Play an album with more than 21 tracks and confirm it doesn't stop at 21
  (regression test for decision 8).
- Play a track in a codec Symphonia can't decode (WMA, Opus) and confirm it
  plays; then check `/transcode/sessions` returns to 0 afterwards.
- Turn shuffle mode on and confirm the queue order in the phone's "up next"
  does *not* change while playback jumps around it. Then use an album's
  Shuffle button and confirm the phone's queue order *does* change.
- Set repeat to "this track" and confirm it replays without re-downloading.
- Open the equaliser, raise a band and confirm you can hear it, then press
  Flat and confirm it goes back. Leave it on across a track change and over
  a station, which build their filters separately. The faders are vertical
  via `writing-mode`, so check on a phone as well that up is louder.
- Play something, open the now playing view and watch the meter: a stereo
  trace scrolling right to left, the two halves moving apart from each
  other, and an empty strip with its centre line a moment after playback
  stops. Leave it across a track change and over a station — they are
  separate loops through the same function. Check a loud modern master and
  something quieter: the first should fill the strip and the second sit
  well inside it, which is the whole point of the 0.7 power in decision 23.
- Browse the library with the now playing view closed and confirm nothing
  is asking for `/api/levels`. It is eleven requests a second and only two
  views can draw it.
- Raise the equaliser preamp until the lamp beside it lights, then drop it.
  The lamp should go out and the red marks should stay in the trace and
  scroll off the left — they are the record of when the clamp was cutting.
- Open the queue and equaliser drawers on a phone and confirm neither
  overlaps the transport bar (regression test for `--np-h`).
- Search, and browse by album and by song title, on a library big enough to
  be slow (thousands of tracks).

- Exercise SlimProto without Music Assistant, using `tools/lms_stub.py`.
  It is a stand-in for MA's server — UDP discovery, the control connection
  and an HTTP server with the audio — following what `aioslimproto` does on
  the wire. It takes an audio file and a script:

      python tools/lms_stub.py some.mp3 full      # start, status, pause, unpause, volume, stop
      python tools/lms_stub.py short.mp3 toend    # let the track finish: the STMu path
      python tools/lms_stub.py big.mp3 full       # over the high-water mark: backpressure

  Then start the daemon and read the stub's log. What to look for, in order:
  a `HELO` with `dev_id=12` and the capability string, `STMc` on the start,
  a `RESP` carrying the stream's own headers, `STMs` when audio begins,
  `elapsed` advancing in real time on the heartbeats, and `STMf`/`STMu` at
  the end. The two that have been wrong and would not be noticed by ear:

  - `elapsed` must **not** go backwards over a pause. It froze at 6882 ms
    across a four-second pause and resumed from there (decision 26).
  - `STMu` must carry the position the track ended at, not 0. Zeroing it in
    the player's clean-up raced the event, so the server was told a track it
    had just played ended at the start.
  - The stub sends an `icy-name` header as MA does, so the track name must
    appear in `/api/status` under `slim.title` and in both the transport bar
    and the now playing view. A stream without the header must leave the
    view reading "Playing" rather than going blank.
  - The server's volume must **not** reach the player until the server is
    what is playing. Send an `audg` while idle or while a Plex track is
    going and `/api/status` must still report the volume you set; it should
    change only once a `strm s` is playing, and change back when it stops.

  With the big file, `buf` must stay at or below the high-water mark and
  `rx` must climb in steps rather than arriving in one go: that is the
  downloader waiting on the player, which is the only thing keeping a whole
  album out of memory.

- Check `curl http://PLAYER:32500/api/status | jq .slim_link` in each of
  the states it has to tell apart. Measured, in order: switched off is
  `{"enabled":false,...}`; a configured server that is not running reports
  `connected:false` with the refusal text; a server that appears reports
  `connected:true` with its address; one found by discovery names itself
  (`"server":"Music Assistant"`); and a server that goes away flips
  `connected` back to false while *keeping* the address and the reason.

- With Music Assistant itself: Settings -> Providers -> + Add Provider ->
  Squeezelite, then confirm RustAmp appears as a player. Play something and
  check its transport and volume slider. Open RustAmp's own now playing view
  during that playback — the meter must move, which is the cheap proof it
  went through `fill_samples` and not a second copy of the loop. Then
  confirm a `media_player` entity for it in Home Assistant through the Music
  Assistant integration, which is the second, cleaner route to the same
  entity that decision 24 reaches by Plex.
- With Music Assistant playing, poll the timeline:
  `curl 'http://PLAYER:32500/player/timeline/poll?commandID=1&includeMetadata=1'`
  must still say `state="stopped"` with no `<Track>` (decision 27 — unlike a
  station, this reports nothing to a controller). Then open the phone app's
  browse view and confirm the player keeps going.

- Confirm the player answers GDM and that the server notices:

      python - <<'EOF'
      import socket
      s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
      s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1); s.settimeout(2.5)
      s.sendto(b"M-SEARCH * HTTP/1.0\r\n\r\n", ("<subnet>.255", 32412))
      while True:
          try: print(s.recvfrom(4096))
          except socket.timeout: break
      EOF

  then `curl -H "X-Plex-Token: ..." http://PMS:32400/clients` must list it
  within about ten seconds, beside any other player on the LAN. In Home
  Assistant, press `button.scan_clients` and confirm a `media_player` entity
  appears, and that it is still there with nothing playing — being in
  `/clients` is what sources it as `"GDM"` rather than `"session"`, and only
  a session-sourced entity goes unavailable when playback stops (decision
  24). Stop the daemon and confirm it drops out again.
- Point `server_url` at an address with nothing on it and start up. It must
  report the failure, find the real server by GDM, say it is using it for
  this run, and then browse normally — with `config.json` unchanged. Then do
  it again with the token cleared and confirm it does *not* claim to have
  recovered.
- With nothing playing, start a song from the phone — it must start, not
  report "Can't start playback" (regression test for decision 13). Then add
  a track from the phone and confirm it joins the queue instead of
  replacing it.

- Tune in a station from the Radio tab: the transport bar should show the
  station, then switch to the track name once an ICY title arrives. Check
  that pausing for a minute and resuming comes back near live rather than a
  minute behind.
- With a station playing, open the phone app on this player: it should show
  the ICY title, the station as the album, and the station logo as artwork,
  and should *keep playing* when you open the browse view (decision 2's
  regression test, which decision 17 is the most likely thing to break).
  Watch one track change: the title must follow it. Then stop from the phone
  and confirm the player stops.
- Star a station, reload the page, and confirm the Radio tab opens on the
  favorites list with the star still filled. Star one from a search and
  check it shows as starred in the top list too. Unstar from inside the
  favorites view and confirm the row goes. Clicking a star must not start
  the station playing.
- Play a station from the favorites list: a stored record has to be enough
  to play from, with no lookup. Then check the failing half of that, which
  no amount of ordinary use will reach — post a uuid radio-browser will
  not resolve together with a real stream url, and confirm it plays rather
  than returning 502:

      curl -X POST 'http://PLAYER:32500/api/radio/play\
        ?uuid=00000000-dead-4000-beef-000000000000&name=Stale\
        &url=https%3A%2F%2Fexample.com%2Fstream'

  Without the url it must still fail, with the reason on stderr.
- Poll the timeline by hand both ways and confirm the gate holds:
  `curl 'http://PLAYER:32500/player/timeline/poll?commandID=1'` must say
  `state="stopped"` with no `<Track>` while a station plays, and the same
  URL with `&includeMetadata=1` must say `state="playing"` with one.

When the phone misbehaves and nothing appears on stderr, run the daemon with
`RUSTAMP_DEBUG_COMPANION=1`. It logs every companion request and its
parameters (token redacted), which is the only way to see what a controller
actually sent. Leave it off otherwise; it's per-request logging.

## Roadmap

Roughly in priority order.

1. **Loudness leveling.** Plex analyzes tracks for this and Plexamp uses
   it; we ignore it. Read `gainRef`/`loudnessAnalysisVersion` from the
   track metadata and apply gain. The gain itself goes in `fill_samples`
   beside the equaliser's preamp, which is already a per-track scalar in
   the right place.

2. **Playlists**, browsing by genre/year, recently added, most played.
   (Browsing by album name and song title, and shuffling a whole artist or
   the whole library, are done.)

3. **Persist state across restarts** so the player resumes where it left
   off.

4. **Companion pubsub websocket.** We're poll-only, which is why
   `pubsub-player` is deliberately absent from `PROTOCOL_CAPABILITIES` —
   advertising it without implementing it makes controllers relay commands
   we'd drop.

5. **Hardware volume** via the ALSA mixer instead of software gain.

### Considered and deliberately deferred

- **Gapless playback.** The device is still opened and closed per track,
  so there is a real seam between them. Judged inaudible in practice on
  this setup; revisit if a continuous album (live set, DJ mix, opera)
  exposes it. Doing it properly means one device held open across tracks of
  the same format, and reworking decision 4's rewind, which currently
  assumes the device buffer belongs to a single track.

- **Streaming instead of buffering whole tracks.** Measured before
  deciding: Symphonia needs 31 KB of an MP3, 131 KB of a FLAC and 623 KB of
  an M4A to produce the first second of audio, with zero seeks — so
  streaming would work. But at ~25 MB/s on the LAN the full-download wait
  is only 0.16 s (mp3), 0.37 s (aac) and 1.23 s (flac), and only on the
  first track, since prefetch covers the rest. Not worth a blocking network
  read in the player thread plus a new starvation path, and it would cost
  the pre-playback truncation retry in decision 6. Revisit if the daemon
  ever runs somewhere with much slower networking.

- **Splitting this into two daemons** — a Plex player and a separate
  SlimProto client. Considered because the modes look independent from
  outside. They are not: what they share is a physical device, not code
  convenience.

  `audio::open` holds one PCM, and two processes both wanting it resolve in
  one of two bad ways depending on whether that box's `default` goes through
  dmix — which is unmeasured on the Buildroot image. If it does not, the
  second daemon fails to open and reads as a dead audio device. If it does,
  the two play *simultaneously* rather than handing over, so Music Assistant
  talks over a Plex track. Under one daemon that question never comes up: a
  `SlimCmd::Play` arriving mid-track breaks out and hands the device on, and
  decision 29 is the order it does that in.

  It would also mean a second copy of the equaliser, the volume law, the
  clamp and the meter, or no meter on Music Assistant playback at all --
  the thing this file's conventions forbid, and the reason SlimProto cost
  almost no DSP. And two volumes, with decision 27's rule (the server's
  `audg` is remembered, not applied, unless the server is what is playing)
  having nothing to apply to. Roadmap item 5 sharpens it: the ALSA mixer is
  also one shared resource.

  The case that would justify it is a SlimProto player on a machine with no
  Plex at all. That is a separate product rather than a second daemon here,
  and it would start by extracting the shared pipeline (`audio.rs`,
  `fill_samples`, the equaliser, the meter, `RadioStream`/`RadioReader`) into
  a crate both binaries depend on — never by duplicating it.

- **DLNA/UPnP renderer.** It would add Home Assistant's native `dlna_dmr`
  and any UPnP controller, and it is the one route that needs no
  cooperation from either end. Deferred because Music Assistant's own docs
  call DLNA its weakest path and say to prefer another protocol where one
  exists — and decisions 25-27 are that protocol.

Not planned: video, photos, Tidal, speaker groups.

## Gotchas when testing

- ALSA card numbers shift when devices are enabled or disabled in
  `/boot/config.txt`. Re-check `aplay -l` before assuming the code is
  wrong.
- On the static musl build, alsa-lib's config directory is compiled in.
  `Dockerfile.armv7-musl` points it at `/usr/share/alsa`, where the Pi keeps
  `alsa.conf`; the configure default is the build prefix inside the image,
  which does not exist on the target. Get it wrong and opening the default
  PCM fails on a machine where `aplay` works fine — so it reads as a dead
  audio device and sends you chasing card numbers and mixer switches rather
  than the build. Only the musl target is affected; the gnu builds link
  against the system libasound and use its paths.
- Over Remote Desktop, Windows redirects audio to the connecting machine
  and exposes a virtual device with a narrow format list.
- Claim codes from plex.tv/claim expire in a few minutes.
- The config file at `~/.config/rustamp/config.json` holds a live Plex
  auth token. Never commit it, never paste it in logs or issues.
  `settings.json` beside it holds no credentials, so it is safe to attach
  to an issue.
- `dirs_config_dir()` honours `XDG_CONFIG_HOME` first, which is the way to
  run a second instance for testing without touching your real config or
  favorites. Registration with plex.tv is the one thing a test run must not
  do: it would add a device to the account. There is no flag for that, so
  gate the `spawn_registration_task` call temporarily and put it back.
- A library can hold an unmatched local album (`guid = local://…`) that
  shares a title with a properly matched one, so the same album name
  appears twice with different artwork and track counts. Plex's own clients
  show both. It's a library metadata problem, not a listing bug — don't
  "fix" it by deduplicating on title, which would hide real tracks.
- Transcode sessions do not close themselves. If transcoding starts
  failing with 400, check `/transcode/sessions` for one left open.
- A web UI that feels slow, where clicking a song takes ten seconds and
  adding to the queue seems to fail, is worth measuring before it is
  debugged. Check the daemon first: if small requests are answered in tens
  of milliseconds and throughput is flat across payload sizes, the daemon is
  fine and the link is the problem — a flat rate regardless of size is a
  link ceiling, not CPU. Seen in practice at 520 KB/s against PMS's
  3.6 MB/s on the same LAN, which made the songs listing take 7.4 s; the
  browser's ~6 connections per host then queue the play request behind it,
  and that is what reads as "the queue is broken".

  On the Pi's BusyBox userland `ip -s` and often `iw` are absent, but
  wpa_supplicant must be there for WPA to associate:
  `wpa_cli signal_poll` reports `RSSI` and `LINKSPEED` without them, and
  `/proc/net/dev` always exists. A `LINKSPEED` of 5 is 802.11b's floor,
  which the rate controller falls back to around -71 dBm. This is adaptive,
  so the same build can be fast one week and slow the next with nothing
  changed in software — don't assume a deploy caused it.
- An empty web UI with artwork missing everywhere, while the phone plays
  fine, means `server_url` in the config no longer reaches the server —
  usually because its DHCP lease moved it. Phone-started playback survives
  that, because it streams from the address the *controller* supplies
  (`state.queue_source`), so the symptom looks like a broken front end. The
  startup probe says which it is, and now also asks the LAN by GDM and
  carries on against the address it finds — so the symptom to expect is one
  line on stderr rather than an empty library. It does not write the new
  address down; see decision 24 for why.
- Roughly one station favicon in six is a dead link, a 403, or an HTML error
  page served with an image URL (6 of 36 in radio-browser's top 40). That is
  normal, not a bug in the proxy: the UI falls back to a placeholder tile.
- Nearly every station plays. Of radio-browser's top 1500, `playable()`
  filters out 169 HLS entries (which removes every station labelled
  UNKNOWN, as it happens), leaving 1331: 1002 MP3, 165 AAC+, 152 AAC,
  9 Ogg, 2 FLV, 1 FLAC. Captures from every one of those classes were run
  through the player's own decoder: MP3, AAC, FLAC and the Ogg Vorbis and
  Ogg FLAC streams play; Ogg Opus and FLV do not. Six stations in 1331.
  There is no transcode fallback here: PMS will not transcode an arbitrary
  URL, so an unplayable station just reports and stops.
- `codecNote()` in the front end encodes exactly those findings, as the
  hover text on a station's codec. It is the one place that claims what
  will and will not play, so a decoder change belongs there too. Note that
  radio-browser labels Vorbis, Ogg FLAC and Opus alike as "OGG": the only
  way to pick Opus out before playing it is the word in the stream URL,
  which is a guess, so the other Ogg streams are flagged as uncertain
  rather than promised.
- **AAC+ does play**, which Symphonia's codec list does not suggest: its
  AAC is LC-only, but HE-AAC is an AAC-LC core plus SBR, so ignoring SBR
  still yields audio — at half the advertised sample rate (22050 Hz,
  verified by decoding captures from three stations), and HE-AAC v2's
  parametric stereo comes out mono. Such a station sounds dull, not
  broken, so do not read a muffled station as a decoder failure.
