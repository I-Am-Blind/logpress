//! The parse tree itself: turning a masked line into a template, and
//! finding which cluster it belongs to.

use super::*;

#[derive(Debug, Default)]
pub(super) struct Tree {
    /// Token count -> node index of the layer-1 child.
    pub(super) lengths: FxHashMap<u32, u32>,
}

/// The miner: one Drain tree per `(service, severity)` scope, one global dense
/// template id space.
#[derive(Debug)]
pub struct Miner {
    pub(super) cfg: DrainConfig,
    pub(super) nodes: Vec<Node>,
    pub(super) clusters: Vec<Cluster>,
    pub(super) templates: Vec<Template>,
    /// service -> severity -> tree
    pub(super) scopes: FxHashMap<Box<str>, FxHashMap<i32, Tree>>,
    /// "scope\u{2}text" -> id, for templates registered by an SDK, not mined.
    pub(super) authored: FxHashMap<Box<str>, u32>,
    pub(super) scan: ScanCounters,
}

impl Default for Miner {
    fn default() -> Self {
        Self::new(DrainConfig::default())
    }
}

impl Miner {
    pub fn new(cfg: DrainConfig) -> Self {
        Miner {
            cfg,
            nodes: Vec::new(),
            clusters: Vec::new(),
            templates: Vec::new(),
            scopes: FxHashMap::default(),
            authored: FxHashMap::default(),
            scan: ScanCounters::default(),
        }
    }

    /// Register a template an SDK authored, bypassing the parse tree.
    ///
    /// The caller supplies the template, so there is nothing to mine: the
    /// result is exact, not inferred, and the mask-and-tree walk can be
    /// skipped entirely. `text` must already be in codec form: `<*>`
    /// markers, no `<#>` wildcards.
    ///
    /// Authored templates share the id space with mined ones and persist
    /// identically, but never enter the tree: a mined line that generalized
    /// an authored cluster would supersede a template the SDK still
    /// references by id.
    pub fn intern_template(&mut self, service: &str, severity: i32, text: &str) -> u32 {
        let scope = scope_key(service, severity);
        let key = format!("{scope}\x02{text}");
        if let Some(&id) = self.authored.get(key.as_str()) {
            return id;
        }
        let id = self.templates.len() as u32;
        // Arity comes from `slot_counts`, which the encoder and probe also
        // use, so all three agree; `var_types` lists wildcards then markers
        // as documented.
        let (n_wild, n_mark) = slot_counts(text);
        let var_types: Vec<MaskType> = std::iter::repeat_n(MaskType::Wildcard, n_wild)
            .chain(std::iter::repeat_n(MaskType::Number, n_mark))
            .collect();
        self.templates.push(Template {
            id,
            scope,
            text: text.to_string(),
            var_types,
            superseded: false,
            overflow: false,
            authored: true,
        });
        self.authored.insert(key.into_boxed_str(), id);
        id
    }

    pub fn config(&self) -> &DrainConfig {
        &self.cfg
    }

    pub fn templates(&self) -> &[Template] {
        &self.templates
    }

    pub fn template(&self, id: u32) -> Option<&Template> {
        self.templates.get(id as usize)
    }

    pub fn cluster_count(&self) -> usize {
        self.clusters.len()
    }

    /// What searching the leaves has cost so far. See [`ScanStats`].
    pub fn scan_stats(&self) -> ScanStats {
        self.scan.snapshot()
    }

    /// Lines counted across every cluster, provisional ones included.
    ///
    /// A caller re-storing data it has already stored must leave this
    /// alone: a sighting promotes a cluster to a template, so counting a
    /// line twice could earn a template on its own. See
    /// `Miner::parse_again`. Exposed so a test can check it; otherwise
    /// invisible from outside.
    pub fn sightings(&self) -> u64 {
        self.clusters.iter().map(|c| c.n_matches).sum()
    }

    /// Rebuild trees from persisted templates so ids survive a restart.
    /// Superseded templates are kept addressable for decoding old blocks but
    /// are not reinstated in the tree.
    pub fn restore(cfg: DrainConfig, templates: Vec<Template>) -> Result<Self> {
        let mut m = Miner::new(cfg);
        let max_id = templates.iter().map(|t| t.id).max();
        let Some(max_id) = max_id else { return Ok(m) };
        // Ids are dense, but a gap is possible if a DB row was lost; fill with
        // inert placeholders so indexing by id stays valid.
        m.templates = vec![
            Template {
                id: 0,
                scope: String::new(),
                text: String::new(),
                var_types: Vec::new(),
                superseded: true,
                overflow: false,
                authored: false,
            };
            max_id as usize + 1
        ];
        let mut seen = vec![false; max_id as usize + 1];
        for t in templates {
            let idx = t.id as usize;
            if seen[idx] {
                return Err(CodecError::Corrupt(format!(
                    "duplicate template id {}",
                    t.id
                )));
            }
            seen[idx] = true;
            m.templates[idx] = t;
        }
        for (idx, ok) in seen.iter().enumerate() {
            if !ok {
                m.templates[idx].id = idx as u32;
            }
        }
        // Reinstate live clusters. Iterate by id so tree shape is deterministic.
        for idx in 0..m.templates.len() {
            let t = &m.templates[idx];
            if t.superseded || t.text.is_empty() {
                continue;
            }
            if t.authored {
                // Restores the dedup index so the call site keeps its id,
                // without re-entering the parse tree.
                let key = format!("{}\x02{}", t.scope, t.text);
                m.authored.insert(key.into_boxed_str(), t.id);
                continue;
            }
            let (service, severity) = {
                let (s, sev) = t.scope_parts();
                (s.to_string(), sev)
            };
            let tokens: Vec<Box<str>> = t.text.split(' ').map(Box::from).collect();
            // Recovers marker hints from `var_types`: wildcards first, then
            // markers in token order.
            let mut hints = t.var_types.iter().skip(t.n_wildcards()).copied();
            let mut mask_types: Vec<(u32, MaskType)> = Vec::new();
            for (ti, tok) in tokens.iter().enumerate() {
                if tok.as_ref() == WILDCARD_TOKEN {
                    continue;
                }
                for _ in 0..crate::mask::marker_count(tok) {
                    mask_types.push((ti as u32, hints.next().unwrap_or(MaskType::Number)));
                }
            }
            let pars = par_count(&tokens) as u32;
            let cluster = Cluster {
                tokens,
                template_id: Some(t.id),
                overflow: t.overflow,
                n_matches: 0,
                mask_types,
                leaf: 0,
                slot: 0,
            };
            let cid = m.clusters.len() as u32;
            m.clusters.push(cluster);
            let toks: Vec<Box<str>> = m.clusters[cid as usize].tokens.clone();
            let toks_ref: Vec<&str> = toks.iter().map(|t| t.as_ref()).collect();
            let leaf = m.descend_or_create(&service, severity, &toks_ref);
            let slot = m.nodes[leaf as usize].attach(cid, pars, literal_bits(&toks));
            let c = &mut m.clusters[cid as usize];
            c.leaf = leaf;
            c.slot = slot;
        }
        Ok(m)
    }

    /// Parse one single-line body.
    ///
    /// Two rules go beyond the paper's miner, which treats every line as
    /// sound and recurring. Real logs have a few percent of lines that are
    /// truncated, mis-decoded, or not from a logger at all, each a shape of
    /// its own:
    ///
    /// 1. Text that fails to decode (`mis_decoded`) is never template
    ///    material; it goes to the raw overflow channel.
    /// 2. A shape must recur before it becomes a template (`min_matches`),
    ///    so one-off lines don't fill the template table with rows nothing
    ///    will ever cite again.
    ///
    /// Both send the line to overflow, stored raw: nothing is lost, and the
    /// line still reconstructs byte for byte. A line held raw only because
    /// its shape was new is rewritten as templated once it earns one.
    pub fn parse(&mut self, service: &str, severity: i32, line: &str) -> Parsed {
        self.mine(service, severity, line).0
    }

    /// Parse one single-line body, and name the shape it landed in.
    ///
    /// The shape is `None` when no template is ever coming for this line:
    /// it never reached the tree, or it landed in an overflow sink. Otherwise
    /// it is the cluster the line belongs to, whether or not that cluster has
    /// earned its template yet. See [`Shape`].
    pub(crate) fn mine(
        &mut self,
        service: &str,
        severity: i32,
        line: &str,
    ) -> (Parsed, Option<Shape>) {
        let m = mask(line);
        self.mine_masked(service, severity, &m)
    }

    pub(crate) fn mine_masked(
        &mut self,
        service: &str,
        severity: i32,
        m: &Masked,
    ) -> (Parsed, Option<Shape>) {
        // Not wrapped in a guard: the body needs `&mut self` throughout, and
        // a guard borrowing `self.scan` would hold that borrow across it.
        if !phases_on() {
            return self.mine_masked_inner(service, severity, m);
        }
        let t = std::time::Instant::now();
        let r = self.mine_masked_inner(service, severity, m);
        self.scan
            .mine_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        r
    }

    fn mine_masked_inner(
        &mut self,
        service: &str,
        severity: i32,
        m: &Masked,
    ) -> (Parsed, Option<Shape>) {
        let tokens: Vec<&str> = m.text.split(' ').collect();
        if tokens.len() < self.cfg.min_stable_tokens || tokens.len() > self.cfg.max_tokens {
            return (Parsed::Overflow, None);
        }
        if mis_decoded(&m.text) || m.vars.iter().any(|v| mis_decoded(&v.raw)) {
            return (Parsed::Overflow, None);
        }

        let cid = match self.tree_search(service, severity, &tokens) {
            Some(cid) => {
                self.update_cluster(cid, &tokens, service, severity);
                cid
            }
            None => {
                let leaf = self.descend_or_create(service, severity, &tokens);
                self.create_cluster(leaf, &tokens, m, service, severity)
            }
        };

        let cluster = &mut self.clusters[cid as usize];
        cluster.n_matches += 1;
        // A sink is not a shape anything can come back for: it holds the lines
        // no template will ever describe, and it says so by having one already.
        if cluster.overflow {
            return (Parsed::Overflow, None);
        }
        let template_id = match cluster.template_id {
            Some(id) => id,
            None if cluster.n_matches >= self.cfg.min_matches => {
                self.promote(cid, service, severity)
            }
            None => return (Parsed::Overflow, Some(Shape(cid))),
        };
        (
            self.split_vars(cid, template_id, &tokens, m),
            Some(Shape(cid)),
        )
    }

    /// The template a line the miner has already counted would be stored
    /// under, without counting it a second time.
    ///
    /// A caller that stored a line raw while its shape was still provisional
    /// offers the line back here once the shape earns its template. The line
    /// has been seen once and has to stay seen once: counting it again would
    /// let a single line earn a template on its own, and folding it into its
    /// cluster a second time would generalise that cluster against itself. So
    /// this only ever reads. [`Parsed::Overflow`] means the line is still where
    /// it belongs.
    pub(crate) fn parse_again(&self, service: &str, severity: i32, line: &str) -> Parsed {
        let m = mask(line);
        let tokens: Vec<&str> = m.text.split(' ').collect();
        let Some(cid) = self.tree_search(service, severity, &tokens) else {
            return Parsed::Overflow;
        };
        let cluster = &self.clusters[cid as usize];
        match cluster.template_id {
            Some(id) if !cluster.overflow => self.split_vars(cid, id, &tokens, &m),
            _ => Parsed::Overflow,
        }
    }

    /// Split a line's mask variables into the ones a wildcard token swallows
    /// and the ones that survive as markers in the template text.
    fn split_vars(&self, cid: u32, template_id: u32, tokens: &[&str], m: &Masked) -> Parsed {
        let cluster = &self.clusters[cid as usize];
        let wild: Vec<bool> = cluster
            .tokens
            .iter()
            .map(|t| t.as_ref() == WILDCARD_TOKEN)
            .collect();

        let mut markers: Vec<MaskVar> = Vec::new();
        let mut per_token: Vec<Vec<&str>> = vec![Vec::new(); tokens.len()];
        for v in &m.vars {
            let ti = v.token as usize;
            if ti < wild.len() && wild[ti] {
                per_token[ti].push(v.raw.as_str());
            } else {
                markers.push(v.clone());
            }
        }
        let mut wildcards = Vec::new();
        for (i, w) in wild.iter().enumerate() {
            if *w {
                // Unmasking a token can only fail if the mask/token
                // bookkeeping disagrees, a bug here, not bad input; fall back
                // to the masked text instead of panicking.
                let raw = crate::mask::unmask(tokens[i], per_token[i].iter().copied())
                    .unwrap_or_else(|_| tokens[i].to_string());
                wildcards.push(raw);
            }
        }
        Parsed::Template {
            template_id,
            wildcards,
            markers,
        }
    }

    fn tree_search(&self, service: &str, severity: i32, tokens: &[&str]) -> Option<u32> {
        let tree = self.scopes.get(service)?.get(&severity)?;
        let mut node = *tree.lengths.get(&(tokens.len() as u32))?;
        for tok in tokens.iter().take(self.cfg.token_layers()) {
            let n = &self.nodes[node as usize];
            let key = descend_key(tok);
            node = match n.children.get(key) {
                Some(&c) => c,
                None => n.wildcard?,
            };
        }
        self.fast_match(&self.nodes[node as usize], tokens)
    }

    /// Pick the best-matching cluster in a leaf: highest similarity, ties
    /// broken by the most wildcards (the paper's `numOfPar`).
    ///
    /// Every candidate in a leaf has the line's token count, so comparing
    /// similarities reduces to comparing the integer `matched` count over
    /// one shared denominator. That lets most candidates be ruled out
    /// without reading a token: one whose parameter count can't close its
    /// shortfall against the current leader is skipped or abandoned
    /// mid-scan, and `matched == n` ends the scan at once, since nothing can
    /// tie or beat it.
    ///
    /// Pruning never rejects a candidate the full comparison would have
    /// accepted, so the leader is always the true best match and ties still
    /// go to the earliest candidate.
    pub(super) fn fast_match(&self, leaf: &Node, tokens: &[&str]) -> Option<u32> {
        let n = tokens.len();
        let mut visited = 0u64;
        let mut compared = 0u64;
        let mut finger = 0u64;
        let mut tokens_seen = 0u64;
        // Once per line, against a leaf that holds hundreds of candidates.
        let want = line_bits(tokens);
        // `matched`, `pars` and the cluster id of the candidate in front.
        let mut best: Option<(usize, usize, u32)> = None;
        // A threshold nothing can clear rules out the whole leaf.
        if let Some(min_matched) = self.min_matched(n) {
            for (i, &cid) in leaf.clusters.iter().enumerate() {
                debug_assert_eq!(self.clusters[cid as usize].tokens.len(), n);
                visited += 1;
                let pars = leaf.pars[i] as usize;
                let needed = match best {
                    // More parameters than the leader takes the tie, so this
                    // candidate only has to equal it.
                    Some((bm, bp, _)) if pars > bp => bm.max(min_matched),
                    Some((bm, _, _)) => (bm + 1).max(min_matched),
                    None => min_matched,
                };
                let literals = n - pars;
                if literals < needed {
                    continue;
                }
                // Sound because a literal bit missing from `want` names a
                // token absent from the line everywhere, so every literal
                // behind a missing bit is unmatched. The popcount is a floor
                // on how many literals are absent, so `literals - missing` is
                // a ceiling on `matched`; below `needed`, the candidate can't
                // win and is skipped without being compared.
                let missing = (leaf.bits[i] & !want).count_ones() as usize;
                if literals - missing < needed {
                    finger += 1;
                    continue;
                }
                compared += 1;
                let Some(matched) = matched_tokens(
                    &self.clusters[cid as usize].tokens,
                    tokens,
                    needed,
                    &mut tokens_seen,
                ) else {
                    continue;
                };
                best = Some((matched, pars, cid));
                if matched == n {
                    break;
                }
            }
        }
        self.scan.record(
            leaf.clusters.len() as u64,
            visited,
            compared,
            finger,
            tokens_seen,
        );
        best.map(|(_, _, cid)| cid)
    }

    /// The fewest matching tokens that clear `sim_threshold` for a line of
    /// `n` tokens, or `None` when nothing does.
    ///
    /// Computes `matched / n` the same way the scan does, not the rearranged
    /// `matched < sim_threshold * n`: that's a different floating-point
    /// expression that can round the other way and shift a cluster
    /// boundary. The test is monotone in `matched`, so the cut is a binary
    /// search over it.
    pub(super) fn min_matched(&self, n: usize) -> Option<usize> {
        if self.below_threshold(n, n) {
            return None;
        }
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.below_threshold(mid, n) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo)
    }

    /// The similarity test the scan applies per candidate.
    #[inline]
    pub(super) fn below_threshold(&self, matched: usize, n: usize) -> bool {
        let sim = if n == 0 {
            1.0
        } else {
            matched as f64 / n as f64
        };
        sim < self.cfg.sim_threshold
    }

    fn descend_or_create(&mut self, service: &str, severity: i32, tokens: &[&str]) -> u32 {
        let tree = self
            .scopes
            .entry(Box::from(service))
            .or_default()
            .entry(severity)
            .or_default();
        let len = tokens.len() as u32;
        let mut node = match tree.lengths.get(&len) {
            Some(&n) => n,
            None => {
                let idx = self.nodes.len() as u32;
                self.nodes.push(Node::default());
                tree.lengths.insert(len, idx);
                idx
            }
        };
        for tok in tokens.iter().take(self.cfg.token_layers()) {
            let key = descend_key(tok);
            let n = &self.nodes[node as usize];
            if let Some(&c) = n.children.get(key) {
                node = c;
                continue;
            }
            // A token that still holds a mask marker is inherently variable and
            // always shares the wildcard child, so the tree cannot fan out on it.
            let use_wildcard = key == WILDCARD_TOKEN || n.children.len() >= self.cfg.max_children;
            if use_wildcard {
                if let Some(w) = n.wildcard {
                    node = w;
                    continue;
                }
                let idx = self.nodes.len() as u32;
                self.nodes.push(Node::default());
                self.nodes[node as usize].wildcard = Some(idx);
                node = idx;
            } else {
                let idx = self.nodes.len() as u32;
                self.nodes.push(Node::default());
                self.nodes[node as usize]
                    .children
                    .insert(Box::from(key), idx);
                node = idx;
            }
        }
        node
    }

    fn create_cluster(
        &mut self,
        leaf: u32,
        tokens: &[&str],
        m: &Masked,
        service: &str,
        severity: i32,
    ) -> u32 {
        let mask_types: Vec<(u32, MaskType)> = m.vars.iter().map(|v| (v.token, v.ty)).collect();
        let toks: Vec<Box<str>> = tokens.iter().map(|t| Box::from(*t)).collect();
        let overflow = stable_tokens(&toks) < self.cfg.min_stable_tokens;
        // A sink labels no event, so it has nothing to earn; it gets its
        // template at once because the *shape* is what has to survive a
        // restart, or the sink stops absorbing and starts fanning out again.
        let template_id = overflow
            .then(|| self.alloc_template(&toks, &mask_types, scope_key(service, severity), true));
        let cid = self.clusters.len() as u32;
        let slot =
            self.nodes[leaf as usize].attach(cid, par_count(&toks) as u32, literal_bits(&toks));
        self.clusters.push(Cluster {
            tokens: toks,
            template_id,
            overflow,
            n_matches: 0,
            mask_types,
            leaf,
            slot,
        });
        cid
    }

    /// Give a cluster that has now recurred often enough its template.
    fn promote(&mut self, cid: u32, service: &str, severity: i32) -> u32 {
        let c = &self.clusters[cid as usize];
        let (toks, mask_types) = (c.tokens.clone(), c.mask_types.clone());
        let tid = self.alloc_template(&toks, &mask_types, scope_key(service, severity), false);
        self.clusters[cid as usize].template_id = Some(tid);
        tid
    }

    /// Fold a matched line into a cluster, generalising the positions it
    /// disagrees with.
    fn update_cluster(&mut self, cid: u32, tokens: &[&str], service: &str, severity: i32) {
        let c = &self.clusters[cid as usize];
        let differs = c
            .tokens
            .iter()
            .zip(tokens)
            .any(|(t, k)| t.as_ref() != WILDCARD_TOKEN && t.as_ref() != *k);
        if c.overflow || !differs {
            return;
        }
        let mut toks = self.clusters[cid as usize].tokens.clone();
        for (i, t) in toks.iter_mut().enumerate() {
            if t.as_ref() != WILDCARD_TOKEN && t.as_ref() != tokens[i] {
                *t = Box::from(WILDCARD_TOKEN);
            }
        }
        let overflow = stable_tokens(&toks) < self.cfg.min_stable_tokens;
        let mask_types = self.clusters[cid as usize].mask_types.clone();
        // A provisional cluster has no template to supersede: it is still
        // learning its own shape, and the versions it passed through on the way
        // were never anything an event could cite.
        let tid = match self.clusters[cid as usize].template_id {
            Some(old_id) => {
                self.templates[old_id as usize].superseded = true;
                let scope = self.templates[old_id as usize].scope.clone();
                Some(self.alloc_template(&toks, &mask_types, scope, overflow))
            }
            // A cluster that generalised itself into a sink before earning a
            // template still has to persist the sink, for the reason
            // `create_cluster` gives.
            None if overflow => {
                Some(self.alloc_template(&toks, &mask_types, scope_key(service, severity), true))
            }
            None => None,
        };
        let pars = par_count(&toks) as u32;
        let c = &mut self.clusters[cid as usize];
        c.tokens = toks;
        if tid.is_some() {
            c.template_id = tid;
        }
        c.overflow = overflow;
        // Generalizing a position turns it into a parameter, so both prune
        // fields must move too, or a stale literal bit would wrongly reject
        // matches.
        let bits = literal_bits(&c.tokens);
        let (leaf, slot) = (c.leaf, c.slot);
        self.nodes[leaf as usize].pars[slot as usize] = pars;
        self.nodes[leaf as usize].bits[slot as usize] = bits;
    }

    fn alloc_template(
        &mut self,
        toks: &[Box<str>],
        mask_types: &[(u32, MaskType)],
        scope: String,
        overflow: bool,
    ) -> u32 {
        let id = self.templates.len() as u32;
        let text = toks.join(" ");
        let mut var_types = Vec::new();
        for t in toks.iter() {
            if t.as_ref() == WILDCARD_TOKEN {
                var_types.push(MaskType::Wildcard);
            }
        }
        for (ti, ty) in mask_types {
            let ti = *ti as usize;
            if ti < toks.len() && toks[ti].as_ref() != WILDCARD_TOKEN {
                var_types.push(*ty);
            }
        }
        self.templates.push(Template {
            id,
            scope,
            text,
            var_types,
            superseded: false,
            overflow,
            authored: false,
        });
        id
    }
}
