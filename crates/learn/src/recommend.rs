//! Recommendations (`impl BuildSource`).
//!
//! Every option shown carries its plain counts (games, wins), its recency- and rank-weighted games, and a shrunk
//! win rate and win probability added (WPA). Counts come from the store's tier B tables at four levels, most
//! specific first: the matchup (this lane opponent), the enemy damage profile, the lane (champion-role), the champion
//! (all roles). Each level's WPA is shrunk toward the next one's, so an option with few matchup games reads like its
//! lane numbers; the option's `basis` names the most specific level with enough games, and `thin` flags an option
//! that had to fall back to the champion's games.
//!
//! Tier A (a model trained on enough of this champion-role's games): the decisions made before the game (runes,
//! summoners, skill max, starting items) are ranked by the model's win chance with that option at the start of an
//! even game, averaged over recent situations of this champion-role with the user's draft put in (weighted by how
//! much their drafts look like the user's), minus the average with the choices actually made in them. The item path
//! is ranked by counts (see `MODEL_KINDS`); in game, `live` ranks next buys by the model given the game state.
//! Tier B: every section is ranked by the counts' shrunk WPA (wins − expected wins).

use crate::backend::Backend;
use crate::features::{ItemClasses, Situation, WeightOptions};
use crate::learner::{Learner, Served};
use anyhow::Result;
use bf_core::build::*;
use bf_core::ddragon::StaticData;
use bf_core::engine::exclusivity::{build_exclusivity_index, is_purchasable_item, ExclusivityIndex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Draft-only contexts are judged at this minute (items owned by then count).
const EVEN_MINUTE: f64 = 20.0;

/// The sections tier A ranks by the model: decisions made before the game. The item path (first item, core, boots,
/// late items) is ranked by counts in both tiers: the model learns what an item adds given the game state, which is
/// what live advice needs (and uses), while at draft time an item's worth is mostly the lead it will build, which the
/// counts' wins minus expected wins measure directly.
const MODEL_KINDS: [OptionKind; 5] = [OptionKind::RunePage, OptionKind::Keystone, OptionKind::Summoners, OptionKind::SkillMax, OptionKind::StartingItems];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecommendConfig {
    pub weights: WeightOptions,
    /// Pseudo-games each level is shrunk with toward the next (the role's own level toward no effect). Why 250: one
    /// game's result has variance 0.25, and real option effects are a few points (sd ≈ 3 pts, variance ≈ 0.001), so
    /// the evidence of n games weighs n / (n + 0.25 / 0.001) ≈ n / (n + 250). 25 lucky games then move an estimate
    /// by a tenth of what they show, 1,000 games by four fifths.
    pub shrink: f64,
    /// A role with fewer games of this champion than this leans on the champion's other roles; above it, a role
    /// stands on its own (Summon Aery on support Ahri says nothing about mid Ahri).
    pub role_min_games: u32,
    /// Weighted games a level needs to be an option's basis.
    pub min_games: f64,
    /// Options shown per section.
    pub per_section: usize,
    /// Training examples a champion-role needs in the model for tier A.
    pub tier_a_min_samples: u64,
    /// Options per section the model scores (the most played ones).
    pub candidates: usize,
    /// Situations the model's win chances are averaged over.
    pub contexts: usize,
    /// Kernel width of the draft similarity.
    pub bandwidth: f64,
}

impl Default for RecommendConfig {
    fn default() -> Self {
        RecommendConfig {
            weights: WeightOptions::default(),
            shrink: 250.0,
            role_min_games: 200,
            min_games: 30.0,
            per_section: 5,
            tier_a_min_samples: 1500,
            candidates: 8,
            contexts: 64,
            bandwidth: 0.35,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Level {
    games: u32,
    wins: u32,
    wg: f64,
    ww: f64,
    we: f64,
}

impl Level {
    fn add(&mut self, c: &OptionCounts, w: f64) {
        self.games += c.games;
        self.wins += c.wins;
        self.wg += w * c.games as f64;
        self.ww += w * c.wins as f64;
        self.we += w * c.expected_wins;
    }
}

#[derive(Clone, Debug)]
struct Stats {
    option: BuildOption,
    matchup: Level,
    profile: Level,
    lane: Level,
    champion: Level,
}

/// An option's estimate from its counts.
#[derive(Clone, Debug)]
struct Estimate {
    wpa: f64,
    basis: Basis,
    level: Level,
    thin: bool,
}

/// Counts of one champion-role, aggregated per option and level.
struct Evidence {
    by_kind: BTreeMap<OptionKind, Vec<Stats>>,
    /// Each kind's weighted base win rate (Σ expected / Σ games at lane level).
    base: BTreeMap<OptionKind, f64>,
    lane_games: u32,
}

/// Display names from Data Dragon.
struct Names {
    runes: HashMap<i64, String>,
    summoners: HashMap<i64, String>,
}

pub struct Recommender {
    source: Arc<dyn DataSource>,
    learner: Option<Arc<Learner>>,
    data: Arc<StaticData>,
    classes: ItemClasses,
    excl: ExclusivityIndex,
    names: Names,
    backend: Arc<dyn Backend>,
    config: RecommendConfig,
}

/// What the plan reads beside the context.
struct PlanInput<'a> {
    start: &'a [RankedOption],
    cores: &'a [RankedOption],
    firsts: &'a [RankedOption],
    /// Late items by their counts: the path after the core (1.5.2), steady from one update to the next.
    lates: &'a [RankedOption],
    /// Every open candidate, best first.
    ranked: &'a [RankedOption],
    counters: &'a [(RankedOption, String)],
    wants: &'a [Want],
    enemy: &'a [i64],
    /// The user's champion deals mostly magic damage.
    magic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WantKind {
    MagicResist,
    Armor,
    AntiHeal,
    ArmorPen,
    MagicPen,
}

impl WantKind {
    fn fits(self, i: &bf_core::ddragon::ItemMeta) -> bool {
        match self {
            WantKind::MagicResist => i.magic_resist > 0.0,
            WantKind::Armor => i.armor > 0.0,
            WantKind::AntiHeal => i.anti_heal,
            WantKind::ArmorPen => i.tags.iter().any(|t| t == "ArmorPenetration"),
            WantKind::MagicPen => i.tags.iter().any(|t| t == "MagicPenetration"),
        }
    }
}

/// Something the enemy's items call for, and why. `lane`: it comes from the lane opponent alone.
struct Want {
    kind: WantKind,
    reason: String,
    lane: bool,
}

impl Want {
    fn new(kind: WantKind, reason: String, lane: bool) -> Want {
        Want { kind, reason, lane }
    }
}

/// Order within a group of equally supported options (call after splitting thin from supported): supported ones by
/// their estimate, then games; thin ones by games played.
fn by_evidence(a: &(f64, RankedOption), b: &(f64, RankedOption)) -> std::cmp::Ordering {
    if a.1.thin {
        b.1.weighted_games.total_cmp(&a.1.weighted_games)
    } else {
        b.0.total_cmp(&a.0).then(b.1.weighted_games.total_cmp(&a.1.weighted_games))
    }
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::Top => "top",
        Role::Jungle => "jungle",
        Role::Middle => "middle",
        Role::Bottom => "bottom",
        Role::Utility => "support",
    }
}

fn basis_name(b: Basis) -> &'static str {
    match b {
        Basis::Matchup => "matchup",
        Basis::Profile => "enemy profile",
        Basis::Lane => "lane",
        Basis::Champion => "champion",
    }
}

/// The parts of a rune page key: (keystone, sub style).
fn page_parts(key: &str) -> Option<(i64, i64)> {
    let mut it = key.split('/');
    let primary = it.next()?;
    let keystone = primary.split(':').nth(1)?.split(',').next()?.parse().ok()?;
    let sub = it.next()?.split(':').next()?.parse().ok()?;
    Some((keystone, sub))
}

/// The options the model scores (indices into `stats`, most played first): the `n` most played and, for rune pages,
/// the most played page of up to `n` more keystones, so a page from another tree can be shown and picked.
fn candidates(stats: &[Stats], kind: OptionKind, n: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..stats.len().min(n)).collect();
    if kind == OptionKind::RunePage {
        let keystone = |i: usize| page_parts(&stats[i].option.key).map(|p| p.0);
        let mut seen: Vec<Option<i64>> = idx.iter().map(|&i| keystone(i)).collect();
        let mut extra = 0;
        for i in idx.len()..stats.len() {
            if extra == n {
                break;
            }
            if !seen.contains(&keystone(i)) {
                seen.push(keystone(i));
                idx.push(i);
                extra += 1;
            }
        }
    }
    idx
}

/// Rune pages (ranked best first) reordered: the best page of each keystone, keystones in `keystones` order (the
/// keystone section's ranking) and then any others in page order, at most `per_section` of them; then the rest of
/// the pages in their order. The top page keeps the top keystone, and a few variants of one keystone never push the
/// other trees out of the list.
fn keystone_spread(pages: Vec<RankedOption>, keystones: &[i64], per_section: usize) -> Vec<RankedOption> {
    let keystone = |o: &RankedOption| page_parts(&o.option.key).map(|p| p.0);
    let mut order: Vec<Option<i64>> = keystones.iter().map(|k| Some(*k)).collect();
    for p in &pages {
        if !order.contains(&keystone(p)) {
            order.push(keystone(p));
        }
    }
    let mut taken = vec![false; pages.len()];
    let mut out = Vec::with_capacity(pages.len());
    for k in order {
        if out.len() == per_section {
            break;
        }
        if let Some(i) = pages.iter().position(|p| keystone(p) == k) {
            taken[i] = true;
            out.push(i);
        }
    }
    out.extend((0..pages.len()).filter(|i| !taken[*i]));
    let mut pages: Vec<Option<RankedOption>> = pages.into_iter().map(Some).collect();
    out.into_iter().filter_map(|i| pages[i].take()).collect()
}

impl Recommender {
    /// `learner`: None for counts only (tier B everywhere).
    pub fn new(source: Arc<dyn DataSource>, learner: Option<Arc<Learner>>, data: Arc<StaticData>, config: RecommendConfig) -> Recommender {
        let mut runes = HashMap::new();
        for t in &data.runes {
            runes.insert(t.id, t.name.clone());
            for s in &t.slots {
                for r in &s.runes {
                    runes.insert(r.id, r.name.clone());
                }
            }
        }
        let summoners = data.summoners.iter().map(|(id, s)| (*id, s.name.clone())).collect();
        let backend = learner.as_ref().map(|l| l.backend()).unwrap_or_else(|| Arc::new(crate::backend::CpuBackend));
        Recommender {
            source,
            learner,
            classes: ItemClasses::new(&data),
            excl: build_exclusivity_index(&data),
            names: Names { runes, summoners },
            data,
            backend,
            config,
        }
    }

    fn champ_name(&self, id: i64) -> String {
        self.data.champion(id).map(|c| c.name.clone()).unwrap_or_else(|| format!("#{id}"))
    }

    fn item_name(&self, id: i64) -> String {
        self.data.item(id).map(|i| i.name.clone()).unwrap_or_else(|| format!("#{id}"))
    }

    /// Display text for an option.
    pub fn label(&self, o: &BuildOption) -> String {
        let rune = |id: i64| self.names.runes.get(&id).cloned().unwrap_or_else(|| format!("#{id}"));
        match o.kind {
            OptionKind::RunePage => {
                let style: i64 = o.key.split(':').next().and_then(|s| s.parse().ok()).unwrap_or(0);
                match page_parts(&o.key) {
                    Some((k, sub)) => format!("{} · {} + {}", rune(k), rune(style), rune(sub)),
                    None => o.key.clone(),
                }
            }
            OptionKind::Keystone => o.key.parse().map(rune).unwrap_or_else(|_| o.key.clone()),
            OptionKind::Summoners => o
                .key
                .split(',')
                .filter_map(|x| x.parse::<i64>().ok())
                .map(|id| self.names.summoners.get(&id).cloned().unwrap_or_else(|| format!("#{id}")))
                .collect::<Vec<_>>()
                .join(" + "),
            OptionKind::SkillMax => o.key.replace('>', " > "),
            OptionKind::SkillOrder => o.key.replace(',', ", "),
            OptionKind::StartingItems => {
                let ids = o.item_ids();
                let mut parts: Vec<(i64, usize)> = vec![];
                for id in ids {
                    match parts.iter_mut().find(|p| p.0 == id) {
                        Some(p) => p.1 += 1,
                        None => parts.push((id, 1)),
                    }
                }
                parts.iter().map(|(id, n)| if *n > 1 { format!("{n}× {}", self.item_name(*id)) } else { self.item_name(*id) }).collect::<Vec<_>>().join(" + ")
            }
            OptionKind::CoreItems => o.item_ids().iter().map(|i| self.item_name(*i)).collect::<Vec<_>>().join(" > "),
            _ => o.item_ids().first().map(|i| self.item_name(*i)).unwrap_or_else(|| o.key.clone()),
        }
    }

    /// The role to use when the draft doesn't say: the champion's most played one, else one from its class.
    fn guess_role(&self, champion: i64) -> Role {
        let mut best: Option<(u32, Role)> = None;
        if let Ok(v) = self.source.volumes(&[]) {
            let mut per: BTreeMap<Role, u32> = BTreeMap::new();
            for x in v.iter().filter(|x| x.champion == champion) {
                *per.entry(x.role).or_default() += x.games;
            }
            for (r, g) in per {
                if best.map(|b| g > b.0).unwrap_or(true) {
                    best = Some((g, r));
                }
            }
        }
        if let Some((_, r)) = best {
            return r;
        }
        let tags = self.data.champion(champion).map(|c| c.tags.clone()).unwrap_or_default();
        match tags.first().map(|s| s.as_str()) {
            Some("Marksman") => Role::Bottom,
            Some("Support") => Role::Utility,
            Some("Mage") | Some("Assassin") => Role::Middle,
            _ => Role::Top,
        }
    }

    fn evidence(&self, champion: i64, role: Role, opponent: Option<i64>, profile: Option<DamageProfile>) -> Result<Evidence> {
        let mut per_role: Vec<(Role, Vec<OptionCounts>)> = vec![];
        for r in Role::ALL {
            per_role.push((r, self.source.counts(&CountQuery { champion, role: r, patches: vec![], kinds: vec![] })?));
        }
        // Age in patches among those with data (and the store's newest), newest = 0.
        let mut patches: Vec<Patch> = per_role.iter().flat_map(|(_, v)| v.iter().map(|c| c.patch)).collect();
        if let Some(p) = self.source.current_patch()? {
            patches.push(p);
        }
        patches.sort();
        patches.dedup();
        let o = &self.config.weights;
        let weight = |c: &OptionCounts| {
            let age = patches.iter().filter(|p| **p > c.patch).count();
            let rank = match c.rank {
                RankBand::MasterPlus => o.master_plus,
                RankBand::Diamond => o.diamond,
                RankBand::Mine => o.me,
            };
            bf_core::jsmath::pow(o.patch_decay, age as f64) * rank
        };
        let mut stats: BTreeMap<BuildOption, Stats> = BTreeMap::new();
        let mut lane_games = 0u32;
        for (r, counts) in &per_role {
            for c in counts {
                let w = weight(c);
                let s = stats.entry(c.option.clone()).or_insert_with(|| Stats { option: c.option.clone(), matchup: Level::default(), profile: Level::default(), lane: Level::default(), champion: Level::default() });
                let any = c.context == CountContext::default();
                if any {
                    s.champion.add(c, w);
                }
                if *r != role {
                    continue;
                }
                if any {
                    s.lane.add(c, w);
                    if c.option.kind == OptionKind::Summoners {
                        lane_games += c.games;
                    }
                } else if c.context.lane_opponent.is_some() && c.context.lane_opponent == opponent && c.context.enemy_profile.is_none() {
                    s.matchup.add(c, w);
                } else if c.context.enemy_profile.is_some() && c.context.enemy_profile == profile && c.context.lane_opponent.is_none() {
                    s.profile.add(c, w);
                }
            }
        }
        let mut by_kind: BTreeMap<OptionKind, Vec<Stats>> = BTreeMap::new();
        for s in stats.into_values() {
            by_kind.entry(s.option.kind).or_default().push(s);
        }
        let base = by_kind
            .iter()
            .map(|(k, v)| {
                let (we, wg) = v.iter().fold((0.0, 0.0), |a, s| if s.lane.wg > 0.0 { (a.0 + s.lane.we, a.1 + s.lane.wg) } else { (a.0 + s.champion.we, a.1 + s.champion.wg) });
                (*k, if wg > 0.0 { we / wg } else { 0.5 })
            })
            .collect();
        Ok(Evidence { by_kind, base, lane_games })
    }

    /// The option's win probability added in this role and situation, and the evidence it rests on.
    ///
    /// Each level is shrunk toward the next: the matchup and the enemy profile toward the role, the role toward no
    /// effect. The champion's other roles are the role's prior only when the role itself is thin (`role_thin`). The
    /// basis is the most specific level with `min_games`; an option without them in this role is `thin` and ranks
    /// after the supported ones (see `recommend_inner`).
    fn estimate(&self, s: &Stats, has_opp: bool, has_profile: bool, role_thin: bool) -> Estimate {
        let k = self.config.shrink;
        let shrink = |l: &Level, prior: f64| (l.ww - l.we + k * prior) / (l.wg + k);
        let role_prior = if role_thin { shrink(&s.champion, 0.0) } else { 0.0 };
        let lane = shrink(&s.lane, role_prior);
        let prof = if has_profile { shrink(&s.profile, lane) } else { lane };
        let wpa = if has_opp { shrink(&s.matchup, prof) } else { prof };
        let min = self.config.min_games;
        let (basis, level) = if has_opp && s.matchup.wg >= min {
            (Basis::Matchup, s.matchup)
        } else if has_profile && s.profile.wg >= min {
            (Basis::Profile, s.profile)
        } else if s.lane.wg >= min || !role_thin {
            // Shown with this role's own games, however few: never counts from other roles.
            (Basis::Lane, s.lane)
        } else {
            (Basis::Champion, s.champion)
        };
        Estimate { wpa, basis, level, thin: level.wg < min || basis == Basis::Champion }
    }

    fn ranked(&self, s: &Stats, e: &Estimate, base: f64, predicted: Option<f64>, wpa: f64) -> RankedOption {
        RankedOption {
            option: s.option.clone(),
            label: self.label(&s.option),
            games: e.level.games,
            wins: e.level.wins,
            weighted_games: e.level.wg,
            win_rate: (base + e.wpa).clamp(0.0, 1.0),
            wpa,
            predicted_win: predicted,
            basis: e.basis,
            thin: e.thin,
        }
    }

    /// Options a section may show at all: real items of the right class.
    fn eligible(&self, o: &BuildOption) -> bool {
        let ids = o.item_ids();
        match o.kind {
            OptionKind::Boots => ids.iter().all(|i| self.classes.boots.contains(i)),
            OptionKind::FirstItem | OptionKind::LateItem => ids.iter().all(|i| self.classes.completed.contains(i)),
            OptionKind::CoreItems => ids.iter().all(|i| self.classes.completed.contains(i)) && self.excl.conflicts(&ids).is_empty(),
            _ => true,
        }
    }

    fn situation_from_draft(&self, ctx: &DraftContext, role: Role, opponent: Option<i64>, profile: Option<DamageProfile>) -> Situation {
        Situation {
            champion: ctx.champion,
            role: Some(role),
            opponent,
            allies: ctx.allies.iter().map(|a| a.0).collect(),
            enemies: ctx.enemies.iter().map(|e| e.0).collect(),
            profile,
            state: crate::features::GameState { minute: 20.0, ..Default::default() },
            ..Default::default()
        }
    }

    /// The model's situations for this draft: recent ones of the champion-role with the user's draft put in, weighted
    /// by draft similarity (on the backend: the GPU when there is one).
    fn contexts(&self, served: &Served, ctx: &DraftContext, role: Role, opponent: Option<i64>, profile: Option<DamageProfile>) -> Vec<(Situation, f64)> {
        let own = served.contexts(ctx.champion, role);
        if own.is_empty() {
            return vec![(self.situation_from_draft(ctx, role, opponent, profile), 1.0)];
        }
        let share = |cs: &[i64]| DamageProfile::magic_share(&self.data, cs).unwrap_or(f64::NAN);
        let info = |c: Option<i64>| -> [f64; 3] {
            match c.and_then(|c| self.data.champion(c)) {
                Some(m) => [m.info.attack / 10.0, m.info.defense / 10.0, m.info.magic / 10.0],
                None => [f64::NAN; 3],
            }
        };
        const D: usize = 6;
        let mut flat = Vec::with_capacity(own.len() * D);
        for s in own {
            let o = info(s.opponent);
            flat.extend_from_slice(&[share(&s.enemies), share(&s.allies), o[0], o[1], o[2], if opponent.is_some() && s.opponent == opponent { 1.0 } else { 0.0 }]);
        }
        let allies: Vec<i64> = ctx.allies.iter().map(|a| a.0).collect();
        let enemies: Vec<i64> = ctx.enemies.iter().map(|a| a.0).collect();
        let o = info(opponent);
        let q = [share(&enemies), share(&allies), o[0], o[1], o[2], if opponent.is_some() { 1.0 } else { f64::NAN }];
        let mut w = vec![0.0; own.len()];
        let h = self.config.bandwidth;
        self.backend.similarities(&flat, own.len(), D, &q, 2.0 * h * h, &mut w);
        let mut idx: Vec<usize> = (0..own.len()).collect();
        idx.sort_by(|a, b| w[*b].total_cmp(&w[*a]).then(a.cmp(b)));
        idx.truncate(self.config.contexts);
        idx.into_iter()
            .map(|i| {
                let mut s = own[i].clone();
                if opponent.is_some() {
                    s.opponent = opponent;
                }
                if !enemies.is_empty() {
                    s.enemies = enemies.clone();
                    s.profile = profile.or(s.profile);
                }
                if !allies.is_empty() {
                    s.allies = allies.clone();
                }
                // An even game: a draft decision's worth is judged before anyone is ahead. With the real leads left in,
                // the model would only credit what an option adds beyond the lead it already helped build.
                s.state = crate::features::GameState { minute: s.state.minute.max(EVEN_MINUTE), ..Default::default() };
                (s, w[i].max(1e-12))
            })
            .collect()
    }

    /// `s` with option `o` chosen instead.
    fn apply(&self, s: &mut Situation, o: &BuildOption, pages: &HashMap<i64, String>) {
        let ids = o.item_ids();
        match o.kind {
            OptionKind::RunePage => {
                if let Some((k, sub)) = page_parts(&o.key) {
                    s.keystone = k;
                    s.sub_style = sub;
                }
                s.rune_page = Some(o.key.clone());
            }
            OptionKind::Keystone => {
                s.keystone = o.key.parse().unwrap_or(0);
                s.rune_page = pages.get(&s.keystone).cloned();
                if let Some((_, sub)) = s.rune_page.as_deref().and_then(page_parts) {
                    s.sub_style = sub;
                }
            }
            OptionKind::Summoners => s.summoners = Some(o.key.clone()),
            OptionKind::SkillMax => s.skill_max = Some(o.key.clone()),
            OptionKind::StartingItems => s.starting = Some(o.key.clone()),
            OptionKind::Boots => s.boots = ids.first().copied(),
            OptionKind::FirstItem => {
                s.items.retain(|x| !ids.contains(x));
                if s.items.is_empty() {
                    s.items.push(ids[0]);
                } else {
                    s.items[0] = ids[0];
                }
            }
            OptionKind::CoreItems => {
                let rest: Vec<i64> = s.items.iter().skip(3).copied().filter(|x| !ids.contains(x)).collect();
                s.items = ids.clone();
                s.items.extend(rest);
            }
            OptionKind::LateItem => {
                s.items.retain(|x| !ids.contains(x));
                if s.items.len() >= 4 {
                    s.items[3] = ids[0];
                } else {
                    s.items.push(ids[0]);
                }
            }
            OptionKind::SkillOrder => {}
        }
    }

    /// The model's win chance with each option (averaged over the contexts), and with the choices actually made.
    fn model_scores(&self, served: &Served, contexts: &[(Situation, f64)], options: &[BuildOption], pages: &HashMap<i64, String>) -> (Vec<f64>, f64) {
        // Pre-game decisions are judged at the start of an even game: their whole effect (see logistic.rs).
        let pregame: Vec<(Situation, f64)> = contexts
            .iter()
            .map(|(s, w)| {
                let mut x = s.clone();
                x.items.clear();
                x.boots = None;
                x.state = crate::features::GameState::default();
                (x, *w)
            })
            .collect();
        let contexts = &pregame;
        let wsum: f64 = contexts.iter().map(|c| c.1).sum();
        let avg = |f: &dyn Fn(&Situation) -> f64| contexts.iter().map(|(s, w)| w * f(s)).sum::<f64>() / wsum;
        let base = avg(&|s| served.predict(s));
        let scores = options
            .iter()
            .map(|o| {
                avg(&|s| {
                    let mut x = s.clone();
                    self.apply(&mut x, o, pages);
                    served.predict(&x)
                })
            })
            .collect();
        (scores, base)
    }

    fn served_for(&self, champion: i64, role: Role) -> Option<Arc<Served>> {
        let s = self.learner.as_ref()?.served()?;
        (s.pair_samples(champion, role) >= self.config.tier_a_min_samples).then_some(s)
    }

    /// Makes sections agree: the core build starts with the first item shown first where it can, late items repeat
    /// neither the core build nor its exclusivity groups, rune pages lead with the best page of each keystone in the
    /// keystone section's order (so the top page has the top keystone, and other trees are always there to pick).
    fn reconcile(&self, sections: &mut [Section]) {
        let top = |sections: &[Section], k: OptionKind| sections.iter().find(|s| s.kind == k).and_then(|s| s.options.first().map(|o| o.option.clone()));
        let first = top(sections, OptionKind::FirstItem);
        let keystones: Vec<i64> = sections
            .iter()
            .find(|s| s.kind == OptionKind::Keystone)
            .map(|s| s.options.iter().filter_map(|o| o.option.key.parse().ok()).collect())
            .unwrap_or_default();
        for s in sections.iter_mut() {
            match s.kind {
                OptionKind::CoreItems => {
                    if let Some(f) = first.as_ref().and_then(|f| f.item_ids().first().copied()) {
                        s.options.sort_by_key(|o| o.option.item_ids().first() != Some(&f));
                    }
                }
                OptionKind::RunePage => s.options = keystone_spread(std::mem::take(&mut s.options), &keystones, self.config.per_section),
                _ => {}
            }
        }
        let core = top(sections, OptionKind::CoreItems).map(|c| c.item_ids()).unwrap_or_default();
        for s in sections.iter_mut() {
            if s.kind == OptionKind::LateItem {
                s.options.retain(|o| o.option.item_ids().iter().all(|i| !core.contains(i) && self.excl.blocker(&core, *i).is_none()));
            }
            // Rune pages: the best page of each keystone, then more pages (see keystone_spread).
            s.options.truncate(if s.kind == OptionKind::RunePage { 2 * self.config.per_section } else { self.config.per_section });
        }
    }

    fn recommend_inner(&self, ctx: &DraftContext) -> Result<BuildRecommendation> {
        let mut notes = vec![];
        let role = match ctx.role {
            Some(r) => r,
            None => {
                let r = self.guess_role(ctx.champion);
                notes.push(format!("Role not assigned: showing {} as {}", self.champ_name(ctx.champion), role_name(r)));
                r
            }
        };
        let opponent = ctx.enemies.iter().find(|e| e.1 == Some(role)).map(|e| e.0);
        let enemies: Vec<i64> = ctx.enemies.iter().map(|e| e.0).collect();
        let profile = DamageProfile::of_team(&self.data, &enemies);
        let ev = self.evidence(ctx.champion, role, opponent, profile)?;
        let served = self.served_for(ctx.champion, role);
        let tier = if served.is_some() { Tier::A } else { Tier::B };
        let contexts = served.as_ref().map(|s| self.contexts(s, ctx, role, opponent, profile)).unwrap_or_default();
        // The most played page for each keystone (what a keystone swap means to the model).
        let mut pages: HashMap<i64, String> = HashMap::new();
        if let Some(v) = ev.by_kind.get(&OptionKind::RunePage) {
            let mut best: HashMap<i64, f64> = HashMap::new();
            for s in v {
                if let Some((k, _)) = page_parts(&s.option.key) {
                    if s.lane.wg > best.get(&k).copied().unwrap_or(-1.0) {
                        best.insert(k, s.lane.wg);
                        pages.insert(k, s.option.key.clone());
                    }
                }
            }
        }
        let mut sections = vec![];
        let mut fell_back: BTreeMap<&'static str, usize> = BTreeMap::new();
        for kind in OptionKind::ALL {
            let all = ev.by_kind.get(&kind).cloned().unwrap_or_default();
            let mut stats: Vec<Stats> = all.into_iter().filter(|s| self.eligible(&s.option) && (s.lane.games > 0 || s.champion.games > 0)).collect();
            // Most played first: the candidate list, and the order ties keep.
            stats.sort_by(|a, b| (b.lane.wg + 1e-3 * b.champion.wg).total_cmp(&(a.lane.wg + 1e-3 * a.champion.wg)).then(a.option.cmp(&b.option)));
            let base = ev.base.get(&kind).copied().unwrap_or(0.5);
            let role_thin = ev.lane_games < self.config.role_min_games;
            let est: Vec<Estimate> = stats.iter().map(|s| self.estimate(s, opponent.is_some(), profile.is_some(), role_thin)).collect();
            let mut options: Vec<(f64, RankedOption)> = vec![];
            let model = served.as_ref().filter(|_| MODEL_KINDS.contains(&kind) && !stats.is_empty());
            if let Some(sv) = model {
                let idx = candidates(&stats, kind, self.config.candidates);
                let opts: Vec<BuildOption> = idx.iter().map(|&i| stats[i].option.clone()).collect();
                let (scores, base_p) = self.model_scores(sv, &contexts, &opts, &pages);
                for (j, &i) in idx.iter().enumerate() {
                    let wpa = scores[j] - base_p;
                    options.push((wpa, self.ranked(&stats[i], &est[i], base, Some(scores[j]), wpa)));
                }
            } else {
                for (s, e) in stats.iter().zip(&est) {
                    options.push((e.wpa, self.ranked(s, e, base, None, e.wpa)));
                }
            }
            // Options with enough games in this role first, by their estimate (ties: more games first); thin ones after
            // them, most played first. A thin option's estimate rests on next to nothing, so it never outranks one the
            // data support, and among thin ones how often high-elo players pick it says more than a few results.
            options.sort_by(|a, b| a.1.thin.cmp(&b.1.thin).then_with(|| by_evidence(a, b)));
            for (_, o) in options.iter().take(self.config.per_section) {
                if o.basis != Basis::Matchup && opponent.is_some() {
                    *fell_back.entry(basis_name(o.basis)).or_default() += 1;
                }
            }
            sections.push(Section { kind, options: options.into_iter().map(|x| x.1).collect() });
        }
        self.reconcile(&mut sections);
        let games = ev.lane_games;
        let pair = format!("{} {}", self.champ_name(ctx.champion), role_name(role));
        if games == 0 {
            notes.push(format!("No games stored yet for {pair}"));
        } else if (games as f64) < self.config.min_games * 4.0 {
            notes.push(format!("Thin data: {games} games of {pair}; options marked thin fall back to the champion's games"));
        }
        if let Some(opp) = opponent {
            if let Some((b, n)) = fell_back.iter().max_by_key(|x| *x.1) {
                notes.push(format!("Matchup against {} is thin for {n} options: they use {b} data", self.champ_name(opp)));
            }
        }
        if let Some(s) = &served {
            notes.push(format!("Ranked by model {} over {} situations like this draft; counts shown beside", s.version(), contexts.len()));
        }
        notes.push("Several options, best first: the choice is yours".into());
        Ok(BuildRecommendation {
            champion: ctx.champion,
            role,
            patch: ctx.patch.or(self.source.current_patch()?),
            tier,
            lane_opponent: opponent,
            enemy_profile: profile,
            games,
            sections,
            model: served.map(|s| s.version()),
            notes,
        })
    }

    // -------------------------------------------------------------------------------------------- live

    /// The enemy's magic share from champions and, once they have items, their items; healing and resist stacking.
    fn enemy_build(&self, ctx: &LiveContext) -> (f64, usize, f64, f64) {
        let champs: Vec<i64> = if ctx.draft.enemies.is_empty() { ctx.enemy_items.iter().map(|e| e.0).collect() } else { ctx.draft.enemies.iter().map(|e| e.0).collect() };
        let champ_share = DamageProfile::magic_share(&self.data, &champs).unwrap_or(0.5);
        let (mut ap, mut ad, mut heal, mut armor, mut mr) = (0.0, 0.0, 0usize, 0.0, 0.0);
        for (_, items) in &ctx.enemy_items {
            for id in items {
                let Some(it) = self.data.item(*id) else { continue };
                let has = |t: &str| it.tags.iter().any(|x| x == t);
                if has("SpellDamage") {
                    ap += 1.0;
                }
                if has("Damage") || has("CriticalStrike") || has("AttackSpeed") {
                    ad += 1.0;
                }
                if has("LifeSteal") || has("SpellVamp") {
                    heal += 1;
                }
                armor += it.armor;
                mr += it.magic_resist;
            }
        }
        let share = if ap + ad > 0.0 { 0.5 * champ_share + 0.5 * ap / (ap + ad) } else { champ_share };
        (share, heal, armor, mr)
    }

    fn live_inner(&self, ctx: &LiveContext) -> Result<LiveAdvice> {
        let d = &ctx.draft;
        let role = d.role.unwrap_or_else(|| self.guess_role(d.champion));
        let opponent = d.enemies.iter().find(|e| e.1 == Some(role)).map(|e| e.0);
        let (share, heal, enemy_armor, enemy_mr) = self.enemy_build(ctx);
        let profile = Some(DamageProfile::from_magic_share(share));
        let ev = self.evidence(d.champion, role, opponent, profile)?;
        let role_thin = ev.lane_games < self.config.role_min_games;
        let owned = &ctx.my_items;
        let has_boots = owned.iter().any(|i| self.classes.boots.contains(i));
        // An owned component of `id` doesn't block it (1.5.2): Tiamat and Ravenous Hydra share Cleave, Sheen and Trinity
        // Force share Spellblade, basic boots and tier-2 boots share Boots, but the shop turns the one into the other.
        let open = |id: i64| -> bool {
            if owned.contains(&id) || !is_purchasable_item(self.data.item(id)) || (has_boots && self.classes.boots.contains(&id)) {
                return false;
            }
            let kept: Vec<i64> = owned.iter().copied().filter(|i| !self.recipe_contains(id, *i)).collect();
            self.excl.blocker(&kept, id).is_none()
        };
        // Per item, the best evidence among the item sections (late items first: in game, that is the question).
        let mut cands: BTreeMap<i64, (Stats, Estimate, OptionKind)> = BTreeMap::new();
        for kind in [OptionKind::LateItem, OptionKind::FirstItem, OptionKind::Boots] {
            for s in ev.by_kind.get(&kind).into_iter().flatten() {
                let id = s.option.item_ids()[0];
                if !self.eligible(&s.option) || !open(id) || cands.contains_key(&id) {
                    continue;
                }
                let e = self.estimate(s, opponent.is_some(), profile.is_some(), role_thin);
                cands.insert(id, (s.clone(), e, kind));
            }
        }
        for s in ev.by_kind.get(&OptionKind::CoreItems).into_iter().flatten() {
            for id in s.option.item_ids() {
                if open(id) && !cands.contains_key(&id) {
                    let st = Stats { option: BuildOption::late_item(id), ..s.clone() };
                    let e = self.estimate(&st, opponent.is_some(), profile.is_some(), role_thin);
                    cands.insert(id, (st, e, OptionKind::LateItem));
                }
            }
        }
        let served = self.served_for(d.champion, role);
        let mut notes = vec![];
        let now = served.as_ref().map(|sv| {
            let x = self.live_situation(ctx, role, opponent, profile);
            (sv.predict_team(&x, self.live_team(ctx, &ctx.my_items, &x).as_ref()), x)
        });
        let mut next: Vec<(f64, RankedOption)> = cands
            .values()
            .map(|(s, e, kind)| {
                let base = ev.base.get(kind).copied().unwrap_or(0.5);
                let (wpa, pred) = match (&served, &now) {
                    (Some(sv), Some((p0, x))) => {
                        let mut y = x.clone();
                        let id = s.option.item_ids()[0];
                        if self.classes.boots.contains(&id) {
                            y.boots = Some(id);
                        } else {
                            y.items.push(id);
                        }
                        // The combat math with the candidate bought (its components leave the inventory).
                        let mut mine: Vec<i64> = ctx.my_items.iter().copied().filter(|i| !self.recipe_contains(id, *i)).collect();
                        mine.push(id);
                        y.combat = self.live_combat(ctx, &mine);
                        let p = sv.predict_team(&y, self.live_team(ctx, &mine, &y).as_ref());
                        (p - p0, Some(p))
                    }
                    _ => (e.wpa, None),
                };
                (wpa, self.ranked(s, e, base, pred, wpa))
            })
            .collect();
        // As in champ select: items the data support in this role first, thin ones after.
        next.sort_by(|a, b| a.1.thin.cmp(&b.1.thin).then_with(|| by_evidence(a, b)).then(a.1.option.cmp(&b.1.option)));
        let ranked_all: Vec<RankedOption> = next.iter().map(|x| x.1.clone()).collect();
        let mut next_buys: Vec<RankedOption> = next.into_iter().map(|x| x.1).take(self.config.per_section).collect();
        let magic_me = DamageProfile::magic_share_of(&self.data, d.champion).unwrap_or(0.5) >= 0.5;
        if next_buys.len() < 2 {
            notes.push(format!("Few games of {} {}: some options come from items that suit the champion, not from games", self.champ_name(d.champion), role_name(role)));
            for id in self.fallback_items(magic_me, &|id| open(id) && !next_buys.iter().any(|o| o.option.item_ids()[0] == id)) {
                if next_buys.len() >= 3 {
                    break;
                }
                next_buys.push(self.plain(id, Basis::Champion));
            }
        }
        // Counters to what the enemy builds.
        let mut wants: Vec<Want> = vec![];
        if share >= 0.6 {
            wants.push(Want::new(WantKind::MagicResist, format!("Enemy damage is mostly magic (about {:.0}%)", share * 100.0), false));
        } else if share <= 0.4 {
            wants.push(Want::new(WantKind::Armor, format!("Enemy damage is mostly physical (about {:.0}%)", (1.0 - share) * 100.0), false));
        }
        if heal >= 2 {
            wants.push(Want::new(WantKind::AntiHeal, format!("Enemies build healing ({heal} items)"), false));
        }
        if enemy_armor >= 150.0 && !magic_me {
            wants.push(Want::new(WantKind::ArmorPen, format!("Enemies stack armor ({enemy_armor:.0})"), false));
        }
        if enemy_mr >= 150.0 && magic_me {
            wants.push(Want::new(WantKind::MagicPen, format!("Enemies stack magic resist ({enemy_mr:.0})"), false));
        }
        // 1.5.0: the lane opponent's own items, components included (in lane they are what the user fights).
        if let Some(opp) = opponent {
            let items: Vec<i64> = ctx.enemy_items.iter().filter(|e| e.0 == opp).flat_map(|e| e.1.iter().copied()).collect();
            let name = self.champ_name(opp);
            let (mut ap, mut ad, mut heals, mut armor) = (0usize, 0usize, 0usize, 0.0);
            for it in items.iter().filter_map(|id| self.data.item(*id)).filter(|it| it.gold_total > 0.0) {
                let has = |t: &str| it.tags.iter().any(|x| x == t);
                ap += has("SpellDamage") as usize;
                ad += (has("Damage") || has("CriticalStrike")) as usize;
                heals += (self.classes.completed.contains(&it.id) && (has("LifeSteal") || has("SpellVamp"))) as usize;
                armor += it.armor;
            }
            let have = |k: WantKind, w: &[Want]| w.iter().any(|x| x.kind == k);
            if ad >= 2 && ap == 0 && !have(WantKind::Armor, &wants) {
                wants.push(Want::new(WantKind::Armor, format!("Lane opponent {name} builds attack damage ({ad} items)"), true));
            } else if ap >= 2 && ad == 0 && !have(WantKind::MagicResist, &wants) {
                wants.push(Want::new(WantKind::MagicResist, format!("Lane opponent {name} builds ability power ({ap} items)"), true));
            }
            if heals >= 1 && !have(WantKind::AntiHeal, &wants) {
                wants.push(Want::new(WantKind::AntiHeal, format!("Lane opponent {name} builds healing"), true));
            }
            if armor >= 80.0 && !magic_me && !have(WantKind::ArmorPen, &wants) {
                wants.push(Want::new(WantKind::ArmorPen, format!("Lane opponent {name} stacks armor ({armor:.0})"), true));
            }
        }
        let mut counters = vec![];
        for Want { reason, kind, .. } in &wants {
            let want = |i: &bf_core::ddragon::ItemMeta| kind.fits(i);
            let mut pool: Vec<i64> = self.classes.completed.iter().copied().filter(|id| open(*id) && self.data.item(*id).map(|i| want(i)).unwrap_or(false)).collect();
            // Items this champion actually builds first, then ones that suit its damage type.
            let played = |id: &i64| cands.get(id).map(|c| c.0.lane.wg + c.0.champion.wg).unwrap_or(0.0);
            let suits = |id: &i64| self.suits(*id, magic_me);
            pool.sort_by(|a, b| played(b).total_cmp(&played(a)).then(suits(b).cmp(&suits(a))).then(a.cmp(b)));
            for id in pool.into_iter().take(2) {
                let o = match cands.get(&id) {
                    Some((s, e, k)) => self.ranked(s, e, ev.base.get(k).copied().unwrap_or(0.5), None, e.wpa),
                    None => self.plain(id, Basis::Champion),
                };
                counters.push((o, reason.clone()));
            }
        }
        if let Some((p, _)) = &now {
            notes.push(format!("Model {} win chance now {:.0}%", served.as_ref().map(|s| s.version()).unwrap_or_default(), p * 100.0));
        }
        notes.push("Several options, best first: the choice is yours".into());
        let enemy: Vec<i64> = ctx.enemy_items.iter().flat_map(|(_, v)| v.iter().copied()).filter(|i| self.classes.is_build_item(*i)).collect();
        let mut buys: Vec<BuyNote> = vec![];
        for id in next_buys.iter().chain(counters.iter().map(|c| &c.0)).map(|o| o.option.item_ids()[0]) {
            if !buys.iter().any(|b| b.item == id) {
                buys.push(self.buy_note(id, &ctx.my_items, ctx.my_gold, &enemy));
            }
        }
        // 1.5.4: the plan's path is the Build page's: the same counts read with the draft's enemy damage profile (not
        // the in-game item mix, which moves all game), cores led by the top first item as the Build page orders them.
        let enemy_champs: Vec<i64> = d.enemies.iter().map(|e| e.0).collect();
        let draft_profile = DamageProfile::of_team(&self.data, &enemy_champs);
        let ev_draft = self.evidence(d.champion, role, opponent, draft_profile)?;
        let (has_opp, has_dp) = (opponent.is_some(), draft_profile.is_some());
        let start = self.ranked_kind(&ev_draft, OptionKind::StartingItems, has_opp, has_dp, role_thin);
        let firsts = self.ranked_kind(&ev_draft, OptionKind::FirstItem, has_opp, has_dp, role_thin);
        let mut cores = self.ranked_kind(&ev_draft, OptionKind::CoreItems, has_opp, has_dp, role_thin);
        if let Some(f) = firsts.first().and_then(|o| o.option.item_ids().first().copied()) {
            cores.sort_by_key(|o| o.option.item_ids().first() != Some(&f));
        }
        let mut pool = ranked_all;
        for o in &next_buys {
            if !pool.iter().any(|p| p.option.item_ids()[0] == o.option.item_ids()[0]) {
                pool.push(o.clone());
            }
        }
        let lates = self.ranked_kind(&ev_draft, OptionKind::LateItem, has_opp, has_dp, role_thin);
        let plan = self.plan(ctx, &PlanInput { start: &start, cores: &cores, firsts: &firsts, lates: &lates, ranked: &pool, counters: &counters, wants: &wants, enemy: &enemy, magic: magic_me }, &open);
        Ok(LiveAdvice { next_buys, counters, predicted_win: now.map(|n| n.0), notes, buys, plan: Some(plan) })
    }

    /// `id`'s components still to buy (owned ones count once), best to start with first: one that answers what the
    /// enemy or the lane opponent builds (armor against attack damage, magic resist against ability power, grievous
    /// wounds against healing…), then one that suits the champion's damage, then the bigger part (more stats now).
    fn part_order(&self, id: i64, owned: &[i64], inp: &PlanInput) -> Vec<i64> {
        let Some(it) = self.data.item(id) else { return vec![] };
        let mut pool = owned.to_vec();
        let mut parts = vec![];
        for c in &it.from {
            match pool.iter().position(|x| x == c) {
                Some(k) => {
                    pool.remove(k);
                }
                None => parts.push(*c),
            }
        }
        let score = |c: i64| -> f64 {
            let Some(m) = self.data.item(c) else { return 0.0 };
            let has = |t: &str| m.tags.iter().any(|x| x == t);
            let answers = inp.wants.iter().filter(|w| w.kind.fits(m)).map(|w| if w.lane { 3.5 } else { 3.0 }).fold(0.0, f64::max);
            let suits = if inp.magic { has("SpellDamage") } else { has("Damage") || has("CriticalStrike") || has("AttackSpeed") };
            answers + if suits { 2.0 } else { 0.0 } + m.gold_total / 1000.0
        };
        parts.sort_by(|a, b| score(*b).total_cmp(&score(*a)).then(a.cmp(b)));
        parts
    }

    /// A section's options in display order (as in champ select, by counts: supported ones by estimate, thin after).
    fn ranked_kind(&self, ev: &Evidence, kind: OptionKind, has_opp: bool, has_profile: bool, role_thin: bool) -> Vec<RankedOption> {
        let base = ev.base.get(&kind).copied().unwrap_or(0.5);
        let mut v: Vec<(f64, RankedOption)> = ev
            .by_kind
            .get(&kind)
            .into_iter()
            .flatten()
            .filter(|s| self.eligible(&s.option) && (s.lane.games > 0 || s.champion.games > 0))
            .map(|s| {
                let e = self.estimate(s, has_opp, has_profile, role_thin);
                (e.wpa, self.ranked(s, &e, base, None, e.wpa))
            })
            .collect();
        v.sort_by(|a, b| a.1.thin.cmp(&b.1.thin).then_with(|| by_evidence(a, b)).then(a.1.option.cmp(&b.1.option)));
        v.into_iter().map(|x| x.1).collect()
    }

    /// The build in buying order from where the user stands (1.5.0). The completed items follow the best core path
    /// that fits what is already built, then the best ranked items; boots come after the first item; an item that
    /// answers what the enemy (or the lane opponent) builds is moved in as the 3rd item (the 2nd for the lane
    /// opponent) unless the plan already has one; a component the user already owns pulls its item to the front.
    /// Each step is priced in order against the user's gold, the components owned counted once.
    fn plan(&self, ctx: &LiveContext, inp: &PlanInput, open: &dyn Fn(i64) -> bool) -> BuildPlan {
        let owned = &ctx.my_items;
        let is_boots = |id: &i64| self.classes.boots.contains(id);
        let mut done: Vec<i64> = vec![];
        for id in owned.iter().filter(|i| self.classes.is_build_item(**i)) {
            if !done.contains(id) {
                done.push(*id);
            }
        }
        let built = done.iter().filter(|i| !is_boots(i)).count();
        let has_boots = done.iter().any(is_boots);
        let gold_of = |id: i64| self.data.item(id).map(|i| i.gold_total).unwrap_or(0.0);
        // Starting items: only before anything is bought (trinkets cost nothing) and in the first two minutes.
        let start = (ctx.game_time_s < 120.0 && owned.iter().all(|i| gold_of(*i) <= 0.0)).then(|| inp.start.first().cloned()).flatten();

        struct Step {
            item: i64,
            why: String,
            counter: bool,
            alternatives: Vec<i64>,
        }
        let mut steps: Vec<Step> = vec![];
        let fits = |id: i64, steps: &[Step]| -> bool {
            let planned: Vec<i64> = steps.iter().map(|s| s.item).collect();
            open(id) && self.excl.blocker(&planned, id).is_none()
        };
        // 1. The core path: the best ranked one that shares the most with the completed items owned.
        let owned_core = |o: &RankedOption| o.option.item_ids().iter().filter(|i| done.contains(i)).count();
        let core = inp
            .cores
            .iter()
            .take(8)
            .filter(|o| {
                let rest: Vec<i64> = o.option.item_ids().into_iter().filter(|i| !done.contains(i)).collect();
                rest.iter().enumerate().all(|(k, i)| open(*i) && self.excl.blocker(&rest[..k], *i).is_none())
            })
            .enumerate()
            .max_by(|(ka, a), (kb, b)| owned_core(a).cmp(&owned_core(b)).then(kb.cmp(ka)))
            .map(|x| x.1);
        if let Some(c) = core {
            for (k, id) in c.option.item_ids().into_iter().enumerate() {
                if !done.contains(&id) && fits(id, &steps) {
                    steps.push(Step { item: id, why: format!("Core item {} ({} games)", k + 1, c.games), counter: false, alternatives: vec![] });
                }
            }
        } else if built == 0 {
            if let Some(f) = inp.firsts.iter().find(|o| fits(o.option.item_ids()[0], &steps)) {
                steps.push(Step { item: f.option.item_ids()[0], why: format!("First item ({} games)", f.games), counter: false, alternatives: vec![] });
            }
        }
        // 2. Boots, chosen for what the enemy builds when this champion's games have such boots.
        let boots: Vec<&RankedOption> = inp.ranked.iter().filter(|o| is_boots(&o.option.item_ids()[0]) && open(o.option.item_ids()[0])).collect();
        let mut boots_step = None;
        if !has_boots && !boots.is_empty() {
            let pick = inp
                .wants
                .iter()
                .find_map(|w| boots.iter().find(|o| o.games > 0 && self.data.item(o.option.item_ids()[0]).map(|i| w.kind.fits(i)).unwrap_or(false)).map(|o| (*o, Some(w))))
                .unwrap_or((boots[0], None));
            let why = match pick.1 {
                Some(w) => w.reason.clone(),
                None if pick.0.games > 0 => format!("Boots ({} games)", pick.0.games),
                None => "Boots".to_string(),
            };
            let alternatives = boots.iter().map(|o| o.option.item_ids()[0]).filter(|i| *i != pick.0.option.item_ids()[0]).take(2).collect();
            boots_step = Some(Step { item: pick.0.option.item_ids()[0], why, counter: pick.1.is_some(), alternatives });
        }
        let slots = (6 - usize::from(has_boots || boots_step.is_some())).saturating_sub(built);
        // 3. Answers to the enemy's build, unless something built, planned or the boots already answer it. 1.5.4: they
        //    come right after the core items still to build (the lane opponent's first), never before them; a cheap
        //    component of the answer (Executioner's Calling, a cloak, a vest) is named for buying early if needed.
        let core_left = steps.len();
        let mut placed = core_left;
        let mut wants: Vec<&Want> = inp.wants.iter().collect();
        wants.sort_by_key(|w| !w.lane);
        for w in wants {
            let answered = |id: &i64| self.data.item(*id).map(|i| w.kind.fits(i)).unwrap_or(false);
            if done.iter().any(answered) || steps.iter().take(slots).any(|s| answered(&s.item)) || boots_step.as_ref().map(|b| answered(&b.item)).unwrap_or(false) {
                continue;
            }
            let Some((o, _)) = inp.counters.iter().find(|(o, r)| *r == w.reason && fits(o.option.item_ids()[0], &steps)) else { continue };
            let at = placed.min(steps.len());
            let alternatives = inp.counters.iter().filter(|(x, r)| *r == w.reason && x.option != o.option).map(|(x, _)| x.option.item_ids()[0]).take(2).collect();
            let id = o.option.item_ids()[0];
            let early = self
                .data
                .item(id)
                .into_iter()
                .flat_map(|it| it.from.iter().copied())
                .filter_map(|c| self.data.item(c))
                .filter(|c| w.kind.fits(c) && c.gold_total <= 1100.0)
                .min_by(|a, b| a.gold_total.total_cmp(&b.gold_total))
                .map(|c| format!(" · {} early if it hurts", c.name))
                .unwrap_or_default();
            let why = if core_left > 0 { format!("After your core: {}{early}", w.reason) } else { format!("{}{early}", w.reason) };
            steps.insert(at, Step { item: id, why, counter: true, alternatives });
            placed = at + 1;
        }
        // 4. The rest: late items by their counts first, so the path stays put as the game state moves (the model's
        //    order shifts with every update), then the ranked items when those run out.
        for o in inp.lates.iter().chain(inp.ranked) {
            if steps.len() >= slots {
                break;
            }
            let id = o.option.item_ids()[0];
            if is_boots(&id) || !self.classes.completed.contains(&id) || !fits(id, &steps) {
                continue;
            }
            let why = if o.games > 0 { format!("Strong next item ({} games)", o.games) } else { "Suits the champion".to_string() };
            steps.push(Step { item: id, why, counter: false, alternatives: vec![] });
        }
        steps.truncate(slots);
        // 5. Components already bought. One that no planned item uses (worth 800+: a real commitment) brings in the
        //    best ranked item built from it; one that pays for 40% of a planned item (or 1,000 gold) moves it first.
        let parts: Vec<i64> = owned.iter().copied().filter(|i| !self.classes.is_build_item(*i) && gold_of(*i) > 0.0 && self.data.item(*i).map(|m| !m.into.is_empty()).unwrap_or(false)).collect();
        for part in &parts {
            if steps.iter().any(|s| self.recipe_contains(s.item, *part)) || gold_of(*part) < 800.0 {
                continue;
            }
            let found = inp.ranked.iter().map(|o| o.option.item_ids()[0]).find(|id| self.classes.completed.contains(id) && self.recipe_contains(*id, *part) && fits(*id, &steps));
            if let Some(id) = found {
                if steps.len() >= slots && !steps.is_empty() {
                    if let Some(k) = steps.iter().rposition(|s| !s.counter) {
                        steps.remove(k);
                    } else {
                        continue;
                    }
                }
                steps.insert(0, Step { item: id, why: format!("Builds from your {}", self.item_name(*part)), counter: false, alternatives: vec![] });
            }
        }
        let progress = |id: i64| gold_of(id) - remaining_cost(&self.data, id, &mut parts.clone());
        if let Some((k, p)) = steps.iter().enumerate().map(|(k, s)| (k, progress(s.item))).max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0))) {
            if k > 0 && (p >= 1000.0 || p >= 0.4 * gold_of(steps[k].item)) {
                let mut s = steps.remove(k);
                if !s.why.starts_with("Builds from") {
                    s.why = format!("Started: you own {:.0} gold of it · {}", p, s.why);
                }
                steps.insert(0, s);
            }
        }
        // Boots after the first completed item (first if one is built already).
        if let Some(b) = boots_step {
            let at = if built == 0 { 1 } else { 0 }.min(steps.len());
            steps.insert(at, b);
        }
        // 6. Alternatives for the item steps: ranked items the plan doesn't have that fit beside the rest.
        let planned: Vec<i64> = steps.iter().map(|s| s.item).collect();
        for k in 0..steps.len() {
            if !steps[k].alternatives.is_empty() || is_boots(&steps[k].item) {
                continue;
            }
            let others: Vec<i64> = planned.iter().copied().filter(|i| *i != steps[k].item).collect();
            steps[k].alternatives = inp
                .ranked
                .iter()
                .map(|o| o.option.item_ids()[0])
                .filter(|id| self.classes.completed.contains(id) && !planned.contains(id) && open(*id) && self.excl.blocker(&others, *id).is_none())
                .take(2)
                .collect();
        }
        // Prices in order: each step uses the components still unused and the gold left after the steps before it.
        let mut pool = owned.clone();
        let mut gold = ctx.my_gold.max(0.0);
        let steps = steps
            .into_iter()
            .map(|s| {
                let mut buy = self.buy_note(s.item, &pool, gold, inp.enemy);
                let parts = self.part_order(s.item, &pool, inp);
                // The part to buy now: the best ranked one the gold covers (else buy_note's biggest affordable part).
                if buy.short > 0 {
                    let cost_of = |p: i64| remaining_cost(&self.data, p, &mut pool.clone()).round() as u32;
                    if let Some(p) = parts.iter().copied().find(|p| cost_of(*p) > 0 && cost_of(*p) as f64 <= gold.floor()) {
                        buy.part = Some(p);
                        buy.part_cost = Some(cost_of(p));
                    }
                }
                remaining_cost(&self.data, s.item, &mut pool);
                gold = (gold - buy.cost as f64).max(0.0);
                let option = if is_boots(&s.item) { BuildOption::boots(s.item) } else { BuildOption::late_item(s.item) };
                PlanStep { item: s.item, label: self.label(&option), buy, why: s.why, counter: s.counter, alternatives: s.alternatives, parts }
            })
            .collect();
        BuildPlan { start, done, steps }
    }

    /// Gold still to pay for `id`, the most expensive affordable part of its recipe, and a reason from the enemy items.
    fn buy_note(&self, id: i64, owned: &[i64], gold: f64, enemy: &[i64]) -> BuyNote {
        let cost = remaining_cost(&self.data, id, &mut owned.to_vec()).round().max(0.0) as u32;
        let gold = gold.max(0.0).floor() as u32;
        let short = cost.saturating_sub(gold);
        let (mut part, mut part_cost) = (None, None);
        if short > 0 {
            let mut nodes = vec![];
            recipe_parts(&self.data, id, &mut nodes, 0);
            let mut best: Option<(u32, i64)> = None;
            for n in nodes {
                if owned.contains(&n) {
                    continue;
                }
                let c = remaining_cost(&self.data, n, &mut owned.to_vec()).round().max(0.0) as u32;
                if c > 0 && c <= gold && best.map(|b| c > b.0 || (c == b.0 && n < b.1)).unwrap_or(true) {
                    best = Some((c, n));
                }
            }
            if let Some((c, n)) = best {
                part = Some(n);
                part_cost = Some(c);
            }
        }
        BuyNote { item: id, cost, short, part, part_cost, reason: self.enemy_reason(id, enemy) }
    }

    /// What in the enemy's items makes `id` fit, when something stands out (counted from the scoreboard's items).
    fn enemy_reason(&self, id: i64, enemy: &[i64]) -> Option<String> {
        let it = self.data.item(id)?;
        let has = |t: &str| it.tags.iter().any(|x| x == t);
        let n = |bit: u8| enemy.iter().filter(|e| self.classes.tags.get(e).map(|m| m & (1 << bit) != 0).unwrap_or(false)).count();
        let (armor, mr, heal, ap, ad) = (n(0), n(1), n(2), n(4), n(5));
        if has("ArmorPenetration") && armor >= 3 {
            Some(format!("{armor} enemy armor items"))
        } else if has("MagicPenetration") && mr >= 3 {
            Some(format!("{mr} enemy magic resist items"))
        } else if it.anti_heal && heal >= 2 {
            Some(format!("{heal} enemy healing items"))
        } else if it.magic_resist > 0.0 && ap >= 4 && ap > ad {
            Some(format!("{ap} enemy ability power items"))
        } else if it.armor > 0.0 && ad >= 4 && ad > ap {
            Some(format!("{ad} enemy attack damage items"))
        } else {
            None
        }
    }

    fn live_situation(&self, ctx: &LiveContext, role: Role, opponent: Option<i64>, profile: Option<DamageProfile>) -> Situation {
        let mut s = self.situation_from_draft(&ctx.draft, role, opponent, profile);
        s.items = ctx.my_items.iter().copied().filter(|i| self.classes.completed.contains(i)).collect();
        s.boots = ctx.my_items.iter().copied().find(|i| self.classes.boots.contains(i));
        s.enemy_items = ctx.enemy_items.iter().flat_map(|(_, v)| v.iter().copied()).filter(|i| self.classes.is_build_item(*i)).collect();
        s.enemy_tags = self.classes.enemy_tag_levels(&s.enemy_items);
        s.combat = self.live_combat(ctx, &ctx.my_items);
        let diff = |a: u8, b: u8| a as f64 - b as f64;
        s.state = crate::features::GameState {
            minute: ctx.game_time_s / 60.0,
            gold_diff: 0.0,
            cs_diff: ctx.opponent_cs.map(|c| ctx.my_cs as f64 - c as f64).unwrap_or(0.0),
            level_diff: ctx.opponent_level.map(|l| ctx.my_level as f64 - l as f64).unwrap_or(0.0),
            kill_diff: ctx.team_kills as f64 - ctx.enemy_kills as f64,
            tower_diff: diff(ctx.towers.0, ctx.towers.1),
            dragon_diff: diff(ctx.dragons.0, ctx.dragons.1),
            baron_diff: diff(ctx.barons.0, ctx.barons.1),
        };
        s
    }

    /// The combat vector in game: the user's items against the enemies' champions, levels and items. Without the
    /// players list (older callers), the enemies' items at the user's level.
    fn live_combat(&self, ctx: &LiveContext, my_items: &[i64]) -> Vec<f32> {
        use crate::combat::{combat_vector, PlayerIn};
        let keep = |v: &[i64]| -> Vec<i64> { v.iter().copied().filter(|i| self.classes.is_build_item(*i)).collect() };
        let mine = keep(my_items);
        let enemies: Vec<(i64, f64, Vec<i64>)> = if ctx.players.is_empty() {
            ctx.enemy_items.iter().map(|(c, v)| (*c, ctx.my_level as f64, keep(v))).collect()
        } else {
            ctx.players.iter().filter(|p| !p.ally).map(|p| (p.champion, p.level as f64, keep(&p.items))).collect()
        };
        let enemies: Vec<PlayerIn> = enemies.iter().map(|(c, l, v)| PlayerIn { champion: *c, level: *l, items: v }).collect();
        combat_vector(&self.data, &PlayerIn { champion: ctx.draft.champion, level: (ctx.my_level as f64).max(1.0), items: &mine }, &enemies)
    }

    /// The team network's view of the game (1.3.0): the user and the nine others from the Live Client. None without
    /// the players list or the combat vector.
    fn live_team(&self, ctx: &LiveContext, my_items: &[i64], x: &Situation) -> Option<crate::teamnet::TeamSample> {
        use crate::teamnet::{player_x, TeamSample};
        if ctx.players.is_empty() || x.combat.len() != crate::combat::COMBAT {
            return None;
        }
        let keep = |v: &[i64]| -> Vec<i64> { v.iter().copied().filter(|i| self.classes.is_build_item(*i)).collect() };
        let mut players = vec![player_x(&self.data, ctx.draft.champion, (ctx.my_level as f64).max(1.0), &keep(my_items))];
        let mut ally = vec![true];
        for p in &ctx.players {
            players.push(player_x(&self.data, p.champion, (p.level as f64).max(1.0), &keep(&p.items)));
            ally.push(p.ally);
        }
        let mut terms = [0.0f32; crate::combat::TERMS];
        terms.copy_from_slice(&x.combat[bf_core::ddragon::ITEM_STATS..]);
        Some(TeamSample { players, ally, me: 0, dense: x.state.dense(), terms })
    }

    /// `part` is somewhere in `id`'s recipe.
    fn recipe_contains(&self, id: i64, part: i64) -> bool {
        let mut parts = vec![];
        recipe_parts(&self.data, id, &mut parts, 0);
        parts.contains(&part)
    }

    fn suits(&self, id: i64, magic: bool) -> bool {
        self.data.item(id).map(|i| i.tags.iter().any(|t| t == if magic { "SpellDamage" } else { "Damage" })).unwrap_or(false)
    }

    /// Completed items that suit the champion's damage type, most expensive first (when there are no games at all).
    fn fallback_items(&self, magic: bool, open: &dyn Fn(i64) -> bool) -> Vec<i64> {
        let mut v: Vec<i64> = self.classes.completed.iter().copied().filter(|id| open(*id) && self.suits(*id, magic)).collect();
        v.sort_by(|a, b| {
            let g = |id: &i64| self.data.item(*id).map(|i| i.gold_total).unwrap_or(0.0);
            g(b).total_cmp(&g(a)).then(a.cmp(b))
        });
        v
    }

    fn plain(&self, id: i64, basis: Basis) -> RankedOption {
        let option = if self.classes.boots.contains(&id) { BuildOption::boots(id) } else { BuildOption::late_item(id) };
        RankedOption { label: self.label(&option), option, games: 0, wins: 0, weighted_games: 0.0, win_rate: 0.5, wpa: 0.0, predicted_win: None, basis, thin: true }
    }
}

impl BuildSource for Recommender {
    fn recommend(&self, ctx: &DraftContext) -> Result<BuildRecommendation> {
        self.recommend_inner(ctx)
    }
    fn live(&self, ctx: &LiveContext) -> Result<LiveAdvice> {
        self.live_inner(ctx)
    }
    fn role_shares(&self) -> HashMap<i64, [f64; 5]> {
        let mut out: HashMap<i64, [f64; 5]> = HashMap::new();
        for v in self.source.volumes(&[]).unwrap_or_default() {
            let k = Role::ALL.iter().position(|r| *r == v.role).unwrap_or(0);
            out.entry(v.champion).or_default()[k] += v.games as f64;
        }
        out
    }
}

/// Gold still to pay for `id` when the items in `pool` are owned: the recipe's own price plus each component's
/// remaining cost, a component owned counting as paid (and used up, so one owned part never pays for two).
fn remaining_cost(data: &bf_core::ddragon::StaticData, id: i64, pool: &mut Vec<i64>) -> f64 {
    if let Some(p) = pool.iter().position(|x| *x == id) {
        pool.remove(p);
        return 0.0;
    }
    let Some(it) = data.item(id) else { return 0.0 };
    let parts: f64 = it.from.iter().map(|c| data.item(*c).map(|x| x.gold_total).unwrap_or(0.0)).sum();
    let combine = (it.gold_total - parts).max(0.0);
    combine + it.from.iter().map(|c| remaining_cost(data, *c, pool)).sum::<f64>()
}

/// Every component in `id`'s recipe, at any depth.
fn recipe_parts(data: &bf_core::ddragon::StaticData, id: i64, out: &mut Vec<i64>, depth: usize) {
    let Some(it) = data.item(id) else { return };
    if depth > 4 {
        return;
    }
    for c in &it.from {
        if !out.contains(c) {
            out.push(*c);
        }
        recipe_parts(data, *c, out, depth + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An item's price from here: the full price with nothing owned, less each owned component (used once).
    #[test]
    fn remaining_cost_counts_owned_components_once() {
        let data = bf_core::testkit::load_test_static_data();
        let (id, it) = data.items.iter().find(|(_, i)| i.from.len() >= 2 && i.from[0] == i.from[1]).or_else(|| data.items.iter().find(|(_, i)| i.from.len() >= 2)).map(|(k, v)| (*k, v.clone())).unwrap();
        assert_eq!(remaining_cost(&data, id, &mut vec![]), it.gold_total);
        let c0 = data.item(it.from[0]).unwrap().gold_total;
        assert_eq!(remaining_cost(&data, id, &mut vec![it.from[0]]), it.gold_total - c0);
        // The item itself owned: nothing to pay.
        assert_eq!(remaining_cost(&data, id, &mut vec![id]), 0.0);
        let mut parts = vec![];
        recipe_parts(&data, id, &mut parts, 0);
        assert!(it.from.iter().all(|c| parts.contains(c)));
    }

    #[test]
    fn page_keys_parse() {
        let k = BuildOption::rune_page(8000, &[8010, 9111, 9104, 8299], 8400, &[8444, 8473], &[5008, 5008, 5011]).key;
        assert_eq!(page_parts(&k), Some((8010, 8400)));
    }

    fn page(keystone: i64, minor: i64) -> RankedOption {
        let option = BuildOption::rune_page(8000, &[keystone, 9111, 9104, minor], 8400, &[8444, 8473], &[5008, 5008, 5011]);
        RankedOption { option, label: String::new(), games: 100, wins: 50, weighted_games: 100.0, win_rate: 0.5, wpa: 0.0, predicted_win: None, basis: Basis::Lane, thin: false }
    }
    fn keystones_of(pages: &[RankedOption]) -> Vec<i64> {
        pages.iter().map(|p| page_parts(&p.option.key).unwrap().0).collect()
    }

    /// Six Conqueror variants rank above every Lethal Tempo and Fleet page: the list still leads with the best page of
    /// each keystone (the keystone section's order), then the remaining variants in their order.
    #[test]
    fn rune_pages_keep_every_keystone() {
        let mut pages: Vec<RankedOption> = (0..6).map(|i| page(8010, 8299 + i)).collect();
        pages.push(page(8021, 8299));
        pages.push(page(8008, 8299));
        pages.push(page(8008, 8014));
        let spread = keystone_spread(pages.clone(), &[8010, 8008, 8021], 5);
        assert_eq!(keystones_of(&spread), vec![8010, 8008, 8021, 8010, 8010, 8010, 8010, 8010, 8008]);
        assert_eq!(spread[0].option, pages[0].option, "the top page stays first");
        assert_eq!(spread[1].option, pages[7].option, "a keystone's best page, not its later variant");
        assert_eq!(spread.len(), pages.len(), "nothing dropped");
        // A keystone missing from the keystone section still gets its best page, after the ranked ones.
        let spread = keystone_spread(pages.clone(), &[8008], 5);
        assert_eq!(keystones_of(&spread)[..3], [8008, 8010, 8021]);
        // At most `per_section` keystones lead.
        let spread = keystone_spread(pages, &[8010, 8008, 8021], 2);
        assert_eq!(keystones_of(&spread)[..3], [8010, 8008, 8010]);
    }
}
