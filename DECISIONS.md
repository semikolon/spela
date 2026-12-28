# Architectural Decisions - spela

## Availability evidence and bounded startup
**Category**: criteria
**Decision:** Treat schedules, indexed sources, verified bytes, and watched history as
separate facts. A synthetic global-streaming timestamp must not hide available sources;
a mostly downloaded file must not be served as though every byte is valid.

**Reasoning:** False precision in metadata caused unavailable Play actions and delayed
real releases; aggregate download percentages hid sparse gaps and imposed unnecessary
startup waits. Prefer explicit evidence, visible uncertainty, and bounded checks.

**Status:** Release-day metadata polling and measured VLC startup gates are implemented.
Persistence/fallback coverage and sustained slow-swarm protection retain explicit limits.
Canonical detail: [episode availability](docs/EPISODE_AVAILABILITY.md) and
[playback readiness](docs/PLAYBACK_READINESS.md). The viewer's choices remain explicit:
no background downloads, optimistic startup only with measured delivery, and single-key
handoff overrides only near the end.

## 2026-04-18: Symptoms Are Signals — Nine Principles of System Intervention
**Decision ID**: d_2026_04_18_36D949B2
**Category**: process
**Decision**: Symptoms Are Signals — Nine Principles of System Intervention
**Rationale**: Automated BUFFERING detection in spela cast_health_monitor killed a self-recovering HLS stream (Apr 18, 2026). Root cause investigation revealed the fix violated nine named SWE principles (dogfooding cost curve, symptoms≠problems, normalization of deviance, Chesterton's Fence, observability before remediation, auto-remediation anti-patterns, Five Whys, primum non nocere, Goodhart's Law). Framework now governs all future system intervention decisions.
**Context**: Triggered by recent significance: architecture: Latest actions are explicit cross-project architectural decisions (MCP Tool raw_cypher_query integration; Graphiti fork divergence) plus governance artifacts (Narration Deduplication; Episode-to-Decision Graduation; Self-Learning Skills). They have broad, cross-team impact and warrant ADR-style documentation and alignment.; integration: Cross-project integration decisions (MCP Tool raw_cypher_query integration; Graphiti fork divergence) plus governance/learning artifacts (Narration Deduplication; Episode-to-Decision Graduation; Self-Learning Skills) and an integration-related change (Path B SpeexDSP AEC) indicate multi-project impact requiring ADR-style documentation and cross-team alignment.; architecture: Recent interactions show cross-project architectural decisions (MCP Tool raw_cypher_query integration; Graphiti fork divergence) and governance/self-learning artifacts (Narration Deduplication; Episode-to-Decision Graduation; Self-Learning Skills), warranting ADR-style documentation and cross-team alignment.
**Status**: Implemented

---

## 2026-12-08: The new-releases list takes candidates from TMDB and scores from MDBList, never Rotten Tomatoes' own pages
**Decision ID**: d_2026_12_08_b5490b07
**Category**: infrastructure
**Decision**: spela's To Watch list of new titles rated 90%+ on Rotten Tomatoes (src/fresh.rs) gets its candidates from TMDB /discover and the scores and review counts from MDBList's batch lookup. Rotten Tomatoes' pages are not read, and a refusal from the site is not worked round.
**Rationale**: He asked for picks 'scraped (by code) from RT's list of new stuff that has 90% scores' so as 'to not have to surf around on RT for anything new and promising'. The first version read RT's browse pages; on the server the site answered 403, and RT's terms forbid automated collection, so getting past the refusal would have meant evading a block. TMDB plus MDBList are the APIs spela already uses, give review counts (a 100% from seven reviews is not listed), and lose only films whose home-release date neither service knows. He was told and approved the Snap key for the sorting the same night ('Yes put it there').
**Context**: Session 2026-12-07/08 in spela; reasoning and measurement in docs/watch_tracker_roadmap.md (To-Watch presentation, the New 90%+ section).
**Status**: Implemented

---

