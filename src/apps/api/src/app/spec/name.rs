//! The word pair and suffix together encode the 48-bit ID minted by Create.

const ID_HEX_DIGITS: usize = 12;
const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const SUFFIX_LEN: usize = 7;
const PAIRS: u64 = (ADJECTIVES.len() * ANIMALS.len()) as u64;
const RADIX: u64 = CROCKFORD.len() as u64;
const _: () = assert!(PAIRS * RADIX.pow(SUFFIX_LEN as u32) >= 1 << (4 * ID_HEX_DIGITS));

pub(super) fn generate(id: &str) -> Option<String> {
    // Only the canonical form has a one-to-one mapping to an integer.
    if id.len() != ID_HEX_DIGITS || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let value = u64::from_str_radix(id, 16).ok()?;
    let pair = (value % PAIRS) as usize;
    let adjective = ADJECTIVES[pair / ANIMALS.len()];
    let animal = ANIMALS[pair % ANIMALS.len()];

    let mut quotient = value / PAIRS;
    let mut suffix = [0; SUFFIX_LEN];
    for digit in suffix.iter_mut().rev() {
        *digit = CROCKFORD[(quotient % RADIX) as usize];
        quotient /= RADIX;
    }
    let suffix = str::from_utf8(&suffix).ok()?;
    Some(format!("{adjective}-{animal}-{suffix}"))
}

// Fixed vocabulary from apps/api/src/box/utils/box-name-generator.ts.
// These positions are part of the encoding. Reordering or resizing either
// list could reissue a name already stored for a different Box.
#[rustfmt::skip]
const ADJECTIVES: [&str; 80] = [
    "agile", "amber", "astute", "bold", "bouncy", "brave", "breezy", "brilliant",
    "brisk", "calm", "cheery", "clever", "cosmic", "cozy", "crimson", "crisp",
    "dapper", "daring", "darting", "deft", "dreamy", "dusky", "eager", "fierce",
    "fluffy", "fresh", "gallant", "gentle", "gliding", "glossy", "golden", "hearty",
    "hovering", "hushed", "indigo", "intrepid", "ivory", "jade", "jaunty", "jolly",
    "jovial", "keen", "lively", "lofty", "lucid", "lunar", "mellow", "mighty",
    "mild", "mystic", "neat", "nebular", "nimble", "opal", "perky", "placid",
    "plucky", "polished", "prismatic", "quick", "radiant", "savvy", "serene", "sharp",
    "silver", "sleek", "snappy", "snug", "soaring", "solar", "sparkly", "starry",
    "swift", "tidy", "tranquil", "valiant", "vibrant", "vivid", "witty", "zippy",
];

#[rustfmt::skip]
const ANIMALS: [&str; 120] = [
    "alpaca", "badger", "bat", "bear", "beaver", "bee", "beluga", "bluebird",
    "bluejay", "bobcat", "bumblebee", "bunny", "butterfly", "calf", "canary", "capybara",
    "cardinal", "cat", "chameleon", "chick", "chickadee", "chinchilla", "chipmunk", "cockatiel",
    "corgi", "cottontail", "crab", "cub", "deer", "dolphin", "dove", "dragonfly",
    "duck", "duckling", "eagle", "falcon", "fawn", "ferret", "finch", "firefly",
    "flamingo", "fox", "frog", "gecko", "goldfinch", "goose", "gosling", "guppy",
    "hamster", "hare", "hawk", "hedgehog", "heron", "hummingbird", "joey", "kangaroo",
    "kit", "kitten", "koala", "ladybug", "lamb", "lemur", "llama", "lovebird",
    "lynx", "magpie", "manatee", "marmot", "meerkat", "mole", "mouse", "narwhal",
    "nightingale", "ocelot", "octopus", "otter", "owl", "owlet", "panda", "parakeet",
    "parrot", "peacock", "pelican", "penguin", "piglet", "platypus", "pony", "porpoise",
    "possum", "puffin", "pup", "puppy", "quokka", "rabbit", "raccoon", "raven",
    "robin", "salamander", "seahorse", "seal", "sheep", "sloth", "snail", "sparrow",
    "squirrel", "starfish", "stingray", "swallow", "swan", "tadpole", "tortoise", "toucan",
    "turtle", "wallaby", "walrus", "whale", "wolf", "wombat", "woodpecker", "wren",
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_word_pair_is_distinct_and_safe_in_a_path() {
        assert!(ADJECTIVES.is_sorted() && ANIMALS.is_sorted());
        let mut names = HashSet::new();
        for value in 0..PAIRS {
            let name = generate(&format!("{value:012x}")).unwrap();
            let pair = name.strip_suffix("-0000000").unwrap();
            let (adjective, animal) = pair.split_once('-').unwrap();
            for word in [adjective, animal] {
                assert!(!word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()));
            }
            assert!(name.len() <= 29);
            assert!(names.insert(name));
        }
    }

    #[test]
    fn suffix_uses_lowercase_crockford_digits_in_order() {
        let mut digits = String::new();
        for value in 0..RADIX {
            let name = generate(&format!("{:012x}", value * PAIRS)).unwrap();
            digits.push_str(name.strip_prefix("agile-alpaca-000000").unwrap());
        }
        assert_eq!(digits, "0123456789abcdefghjkmnpqrstvwxyz");
    }

    #[test]
    fn rejects_noncanonical_ids() {
        for id in [
            "",
            "123456789ab",
            "1000000000000",
            "A00000000000",
            "+00000000000",
            "00000000000g",
        ] {
            assert!(generate(id).is_none(), "{id}");
        }
    }
}
