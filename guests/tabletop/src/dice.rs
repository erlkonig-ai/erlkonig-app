use super::*;

#[derive(Debug, PartialEq)]
struct Dice {
    n: usize,
    sides: u32,
    fate: bool,
    modifier: i32,
    target: Option<i32>,
}

fn number(s: &str, low: u32, high: u32) -> Answer<u32> {
    s.parse::<u32>()
        .ok()
        .filter(|n| s.bytes().all(|c| c.is_ascii_digit()) && (low..=high).contains(n))
        .ok_or_else(|| format!("expected integer in {low}..={high}, got {s:?}"))
}

impl Dice {
    fn parse(spec: &str) -> Answer<Self> {
        if spec.len() > 32 {
            return Err("spec exceeds 32 bytes".into());
        }
        let (n, tail) = spec
            .split_once(['d', 'D'])
            .ok_or("expected NdS, NdS+M, NdS-M, NdF or NdS>=T")?;
        let n = number(n, 1, 100)? as usize;
        let (die, suffix) = tail.split_at(tail.find(['+', '-', '>']).unwrap_or(tail.len()));
        let fate = die.eq_ignore_ascii_case("F");
        let sides = if fate { 3 } else { number(die, 2, 1000)? };
        let mut target = None;
        let mut modifier = 0;
        if let Some(t) = suffix.strip_prefix(">=") {
            if fate {
                return Err("Fate dice do not support target pools".into());
            }
            target = Some(number(t, 1, sides)? as i32);
        } else if !suffix.is_empty() {
            let sign = match suffix.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return Err("expected >= for a pool".into()),
            };
            modifier = sign * number(&suffix[1..], 0, 1_000_000)? as i32;
        }
        Ok(Self {
            n,
            sides,
            fate,
            modifier,
            target,
        })
    }
    fn roll(&self, key: Seed, prior: Option<&[i32]>) -> Vec<i32> {
        let mut words = stream(key);
        (0..self.n)
            .map(|i| {
                if let (Some(old), Some(t)) = (prior, self.target) {
                    if old[i] >= t {
                        return old[i];
                    }
                }
                sample(&mut words, self.sides) as i32 + if self.fate { -1 } else { 1 }
            })
            .collect()
    }
    fn render(&self, faces: &[i32]) -> String {
        let total = faces.iter().sum::<i32>() + self.modifier;
        let successes = self
            .target
            .map(|t| faces.iter().filter(|&&f| f >= t).count().to_string())
            .unwrap_or_else(|| "-".into());
        format!("faces={faces:?} total={total} successes={successes}")
    }
}

fn stored(host: &Host, id: Id) -> Answer<(String, Dice, Vec<i32>, Seed)> {
    let f = host.facts(ROLE);
    let (s, h, k) = one(
        find!(
            (s: Text, h: Text, k: Seed),
            pattern!(&f, [{ id @
                metadata::tag: &KIND_DICE_ROLL_ID,
                schema::spec: ?s,
                schema::faces: ?h,
                schema::seed: ?k,
            }])
        ),
        "roll",
    )?;
    let spec = text(host, s)?;
    let dice = Dice::parse(&spec)?;
    let faces = text(host, h)?
        .split_whitespace()
        .map(|x| x.parse::<i32>().map_err(|_| "invalid stored face"))
        .collect::<Result<Vec<_>, _>>()?;
    let first = if dice.fate { -1 } else { 1 };
    if faces.len() != dice.n
        || faces
            .iter()
            .any(|&v| !(first..first + dice.sides as i32).contains(&v))
    {
        return Err("invalid stored faces".into());
    }
    Ok((spec, dice, faces, k))
}

pub(super) fn dice_roll(host: &Host) -> Answer {
    host.only_arguments(&["spec", "push_of", "actor", "label"])?;
    let spec = required(host, "spec")?;
    let dice = Dice::parse(&spec)?;
    let parent = host
        .string("push_of")?
        .map(|s| exact(&s).ok_or("push_of needs an exact 32-hex roll ID"))
        .transpose()?;
    let mut prior = None;
    if let Some(id) = parent {
        host.require_complete(ROLE)?;
        let (_, old, faces, _) = stored(host, id)?;
        if dice.target.is_none() || old != dice {
            return Err("push requires a matching success pool".into());
        }
        prior = Some(faces);
    }
    let key = seed(host)?;
    let faces = dice.roll(key, prior.as_deref());
    let values = faces
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let actor = arg(host, "actor")?;
    let label = arg(host, "label")?;
    let at = host.now_tai()?;
    let id = stage(
        host,
        entity! { _ @
            metadata::tag: KIND_DICE_ROLL_ID,
            metadata::created_at: at,
            schema::seed: key,
            schema::spec: spec.as_str(),
            schema::faces: values,
            schema::push_of?: parent,
            schema::actor?: actor,
            metadata::description?: label,
        },
    )?;
    Ok(format!(
        "roll={id:x} spec={spec} {} seed={}{}\n",
        dice.render(&faces),
        hex(key),
        lineage(parent)
    ))
}

fn lineage(parent: Option<Id>) -> String {
    parent
        .map(|id| format!(" push_of={id:x}"))
        .unwrap_or_default()
}

pub(super) fn dice_history(host: &Host) -> Answer {
    host.only_arguments(&["limit", "actor"])?;
    let limit = host.integer("limit")?.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("limit must be 1..=100".into());
    }
    let f = host.facts(ROLE);
    let mut rows: Vec<_> = if let Some(actor) = arg(host, "actor")? {
        find!(
            (at: Time, id: Id),
            pattern!(&f, [{ ?id @
                metadata::tag: &KIND_DICE_ROLL_ID,
                metadata::created_at: ?at,
                schema::actor: actor.as_str(),
            }])
        )
        .collect()
    } else {
        find!(
            (at: Time, id: Id),
            pattern!(&f, [{ ?id @
                metadata::tag: &KIND_DICE_ROLL_ID,
                metadata::created_at: ?at,
            }])
        )
        .collect()
    };
    rows.sort_unstable_by_key(|(at, id)| (at.raw, *id));
    let mut out = String::new();
    for (at, id) in rows.into_iter().rev().take(limit as usize) {
        let (spec, dice, faces, k) = stored(host, id)?;
        let parent = optional(
            find!(p: Id, pattern!(&f, [{ id @ schema::push_of: ?p }])),
            "push_of",
        )?;
        writeln!(
            out,
            "roll={id:x} spec={spec} {} seed={}{} {}",
            dice.render(&faces),
            hex(k),
            lineage(parent),
            details(host, id, at)?
        )
        .unwrap();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grammar() {
        for bad in [
            "",
            "d6",
            "0d6",
            "101d6",
            "1d1",
            "2d1001",
            "1dF>=2",
            "2d6>2",
            "1d6>=7",
            "2d6>=0",
            "1d6++3",
            "1d6-",
            "-3d6",
            "1d6+1000001",
            "2d6-4>=3",
        ] {
            assert!(Dice::parse(bad).is_err(), "{bad}");
        }
        for good in ["1d2", "100D1000", "2d6+3", "2d6-2", "4dF", "5d6>=6"] {
            Dice::parse(good).unwrap();
        }
    }
    #[test]
    fn push_consumes_only_misses() {
        let dice = Dice::parse("5d6>=5").unwrap();
        let key = Inline::new([1; 32]);
        let fresh = dice.roll(key, None);
        assert_eq!(
            dice.roll(key, Some(&[6, 1, 5, 4, 6])),
            [6, fresh[0], 5, fresh[1], 6]
        );
    }
}
