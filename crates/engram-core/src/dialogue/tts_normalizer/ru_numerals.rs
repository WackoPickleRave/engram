//! Parametric Russian cardinal & ordinal declension (6 cases × gender × plural)
//! and case-aware unit inflection for TTS normalization.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Case {
    Nom,
    Gen,
    Dat,
    Acc,
    Ins,
    Prep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gender {
    Masculine,
    Feminine,
    Neuter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluralForm {
    One,
    Few,
    Many,
}

impl Case {
    #[inline]
    const fn idx(self) -> usize {
        match self {
            Case::Nom => 0,
            Case::Gen => 1,
            Case::Dat => 2,
            Case::Acc => 3,
            Case::Ins => 4,
            Case::Prep => 5,
        }
    }
}

pub(crate) fn plural_form(n: u64) -> PluralForm {
    let mod100 = n % 100;
    let mod10 = n % 10;
    if (11..=14).contains(&mod100) {
        PluralForm::Many
    } else if mod10 == 1 {
        PluralForm::One
    } else if (2..=4).contains(&mod10) {
        PluralForm::Few
    } else {
        PluralForm::Many
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct UnitForms {
    pub gender: Gender,
    pub nom_sg: &'static str,
    pub gen_sg: &'static str,
    pub few_nom: &'static str,
    pub dat_sg: &'static str,
    pub acc_sg: &'static str,
    pub ins_sg: &'static str,
    pub prep_sg: &'static str,
    pub gen_pl: &'static str,
    pub dat_pl: &'static str,
    pub ins_pl: &'static str,
    pub prep_pl: &'static str,
    pub suffix: &'static str,
}

impl UnitForms {
    pub(crate) const fn invariable(
        gender: Gender,
        word: &'static str,
        suffix: &'static str,
    ) -> Self {
        Self {
            gender,
            nom_sg: word,
            gen_sg: word,
            few_nom: word,
            dat_sg: word,
            acc_sg: word,
            ins_sg: word,
            prep_sg: word,
            gen_pl: word,
            dat_pl: word,
            ins_pl: word,
            prep_pl: word,
            suffix,
        }
    }

    pub(crate) const fn with_suffix(mut self, suffix: &'static str) -> Self {
        self.suffix = suffix;
        self
    }

    pub(crate) fn pick(&self, form: PluralForm, ends_in_scale: bool, case: Case) -> &'static str {
        if ends_in_scale {
            return self.gen_pl;
        }
        match case {
            Case::Nom => match form {
                PluralForm::One => self.nom_sg,
                PluralForm::Few => self.few_nom,
                PluralForm::Many => self.gen_pl,
            },
            Case::Acc => match form {
                PluralForm::One => self.acc_sg,
                PluralForm::Few => self.few_nom,
                PluralForm::Many => self.gen_pl,
            },
            Case::Gen => match form {
                PluralForm::One => self.gen_sg,
                PluralForm::Few | PluralForm::Many => self.gen_pl,
            },
            Case::Dat => match form {
                PluralForm::One => self.dat_sg,
                PluralForm::Few | PluralForm::Many => self.dat_pl,
            },
            Case::Ins => match form {
                PluralForm::One => self.ins_sg,
                PluralForm::Few | PluralForm::Many => self.ins_pl,
            },
            Case::Prep => match form {
                PluralForm::One => self.prep_sg,
                PluralForm::Few | PluralForm::Many => self.prep_pl,
            },
        }
    }
}

macro_rules! masc_unit {
    ($(#[$meta:meta])* $name:ident, $nom:expr, $gen:expr, $dat:expr, $ins:expr, $prep:expr, $gpl:expr, $dpl:expr, $ipl:expr, $ppl:expr) => {
        $(#[$meta])*
        pub(crate) const $name: UnitForms = UnitForms {
            gender: Gender::Masculine,
            nom_sg: $nom,
            gen_sg: $gen,
            few_nom: $gen,
            dat_sg: $dat,
            acc_sg: $nom,
            ins_sg: $ins,
            prep_sg: $prep,
            gen_pl: $gpl,
            dat_pl: $dpl,
            ins_pl: $ipl,
            prep_pl: $ppl,
            suffix: "",
        };
    };
}

macro_rules! fem_unit {
    ($name:ident, $nom:expr, $gen:expr, $dat:expr, $acc:expr, $ins:expr, $prep:expr, $gpl:expr, $dpl:expr, $ipl:expr, $ppl:expr) => {
        pub(crate) const $name: UnitForms = UnitForms {
            gender: Gender::Feminine,
            nom_sg: $nom,
            gen_sg: $gen,
            few_nom: $gen,
            dat_sg: $dat,
            acc_sg: $acc,
            ins_sg: $ins,
            prep_sg: $prep,
            gen_pl: $gpl,
            dat_pl: $dpl,
            ins_pl: $ipl,
            prep_pl: $ppl,
            suffix: "",
        };
    };
}

// Currencies
masc_unit!(
    UNIT_RUBLE,
    "рубль", "рубля", "рублю", "рублём", "рубле", "рублей", "рублям", "рублями", "рублях"
);
masc_unit!(
    UNIT_DOLLAR,
    "доллар", "доллара", "доллару", "долларом", "долларе", "долларов", "долларам", "долларами", "долларах"
);
pub(crate) const UNIT_EURO: UnitForms = UnitForms::invariable(Gender::Masculine, "евро", "");
masc_unit!(
    UNIT_POUND,
    "фунт", "фунта", "фунту", "фунтом", "фунте", "фунтов", "фунтам", "фунтами", "фунтах"
);
fem_unit!(
    UNIT_YEN,
    "иена", "иены", "иене", "иену", "иеной", "иене", "иен", "иенам", "иенами", "иенах"
);

// Percentages & temperature
masc_unit!(
    UNIT_PERCENT,
    "процент", "процента", "проценту", "процентом", "проценте", "процентов", "процентам", "процентами", "процентах"
);
pub(crate) const UNIT_PERMILLE: UnitForms =
    UnitForms::invariable(Gender::Masculine, "промилле", "");
masc_unit!(
    UNIT_DEGREE,
    "градус", "градуса", "градусу", "градусом", "градусе", "градусов", "градусам", "градусами", "градусах"
);
pub(crate) const UNIT_DEGREE_C: UnitForms = UNIT_DEGREE.with_suffix(" Цельсия");
pub(crate) const UNIT_DEGREE_F: UnitForms = UNIT_DEGREE.with_suffix(" Фаренгейта");

// Distance, mass, volume
masc_unit!(
    UNIT_KM,
    "километр", "километра", "километру", "километром", "километре", "километров", "километрам", "километрами", "километрах"
);
masc_unit!(
    UNIT_M,
    "метр", "метра", "метру", "метром", "метре", "метров", "метрам", "метрами", "метрах"
);
masc_unit!(
    UNIT_CM,
    "сантиметр", "сантиметра", "сантиметру", "сантиметром", "сантиметре", "сантиметров", "сантиметрам", "сантиметрами", "сантиметрах"
);
masc_unit!(
    UNIT_MM,
    "миллиметр", "миллиметра", "миллиметру", "миллиметром", "миллиметре", "миллиметров", "миллиметрам", "миллиметрами", "миллиметрах"
);
pub(crate) const UNIT_MMHG: UnitForms = UNIT_MM.with_suffix(" ртутного столба");
pub(crate) const UNIT_KMH: UnitForms = UNIT_KM.with_suffix(" в час");
pub(crate) const UNIT_KMS: UnitForms = UNIT_KM.with_suffix(" в секунду");
pub(crate) const UNIT_MPS: UnitForms = UNIT_M.with_suffix(" в секунду");

masc_unit!(
    UNIT_KG,
    "килограмм", "килограмма", "килограмму", "килограммом", "килограмме", "килограммов", "килограммам", "килограммами", "килограммах"
);
masc_unit!(
    UNIT_G,
    "грамм", "грамма", "грамму", "граммом", "грамме", "граммов", "граммам", "граммами", "граммах"
);
masc_unit!(
    UNIT_ML,
    "миллилитр", "миллилитра", "миллилитру", "миллилитром", "миллилитре", "миллилитров", "миллилитрам", "миллилитрами", "миллилитрах"
);
masc_unit!(
    UNIT_L,
    "литр", "литра", "литру", "литром", "литре", "литров", "литрам", "литрами", "литрах"
);

// Area & volume with inflected adjective
pub(crate) const UNIT_SQ_CM: UnitForms = UnitForms {
    gender: Gender::Masculine,
    nom_sg: "квадратный сантиметр",
    gen_sg: "квадратного сантиметра",
    few_nom: "квадратных сантиметра",
    dat_sg: "квадратному сантиметру",
    acc_sg: "квадратный сантиметр",
    ins_sg: "квадратным сантиметром",
    prep_sg: "квадратном сантиметре",
    gen_pl: "квадратных сантиметров",
    dat_pl: "квадратным сантиметрам",
    ins_pl: "квадратными сантиметрами",
    prep_pl: "квадратных сантиметрах",
    suffix: "",
};
pub(crate) const UNIT_SQ_KM: UnitForms = UnitForms {
    gender: Gender::Masculine,
    nom_sg: "квадратный километр",
    gen_sg: "квадратного километра",
    few_nom: "квадратных километра",
    dat_sg: "квадратному километру",
    acc_sg: "квадратный километр",
    ins_sg: "квадратным километром",
    prep_sg: "квадратном километре",
    gen_pl: "квадратных километров",
    dat_pl: "квадратным километрам",
    ins_pl: "квадратными километрами",
    prep_pl: "квадратных километрах",
    suffix: "",
};
pub(crate) const UNIT_SQ_M: UnitForms = UnitForms {
    gender: Gender::Masculine,
    nom_sg: "квадратный метр",
    gen_sg: "квадратного метра",
    few_nom: "квадратных метра",
    dat_sg: "квадратному метру",
    acc_sg: "квадратный метр",
    ins_sg: "квадратным метром",
    prep_sg: "квадратном метре",
    gen_pl: "квадратных метров",
    dat_pl: "квадратным метрам",
    ins_pl: "квадратными метрами",
    prep_pl: "квадратных метрах",
    suffix: "",
};
pub(crate) const UNIT_CU_M: UnitForms = UnitForms {
    gender: Gender::Masculine,
    nom_sg: "кубический метр",
    gen_sg: "кубического метра",
    few_nom: "кубических метра",
    dat_sg: "кубическому метру",
    acc_sg: "кубический метр",
    ins_sg: "кубическим метром",
    prep_sg: "кубическом метре",
    gen_pl: "кубических метров",
    dat_pl: "кубическим метрам",
    ins_pl: "кубическими метрами",
    prep_pl: "кубических метрах",
    suffix: "",
};

// Time & pieces
masc_unit!(
    UNIT_HOUR,
    "час", "часа", "часу", "часом", "часе", "часов", "часам", "часами", "часах"
);
fem_unit!(
    UNIT_MINUTE,
    "минута", "минуты", "минуте", "минуту", "минутой", "минуте", "минут", "минутам", "минутами", "минутах"
);
fem_unit!(
    UNIT_SECOND,
    "секунда", "секунды", "секунде", "секунду", "секундой", "секунде", "секунд", "секундам", "секундами", "секундах"
);
fem_unit!(
    UNIT_MS,
    "миллисекунда", "миллисекунды", "миллисекунде", "миллисекунду", "миллисекундой", "миллисекунде", "миллисекунд", "миллисекундам", "миллисекундами", "миллисекундах"
);
fem_unit!(
    UNIT_PIECE,
    "штука", "штуки", "штуке", "штуку", "штукой", "штуке", "штук", "штукам", "штуками", "штуках"
);

// Data & electronics
masc_unit!(
    UNIT_KB,
    "килобайт", "килобайта", "килобайту", "килобайтом", "килобайте", "килобайт", "килобайтам", "килобайтами", "килобайтах"
);
masc_unit!(
    UNIT_MB,
    "мегабайт", "мегабайта", "мегабайту", "мегабайтом", "мегабайте", "мегабайт", "мегабайтам", "мегабайтами", "мегабайтах"
);
masc_unit!(
    UNIT_GB,
    "гигабайт", "гигабайта", "гигабайту", "гигабайтом", "гигабайте", "гигабайт", "гигабайтам", "гигабайтами", "гигабайтах"
);
masc_unit!(
    UNIT_TB,
    "терабайт", "терабайта", "терабайту", "терабайтом", "терабайте", "терабайт", "терабайтам", "терабайтами", "терабайтах"
);
masc_unit!(
    UNIT_KBIT,
    "килобит", "килобита", "килобиту", "килобитом", "килобите", "килобит", "килобитам", "килобитами", "килобитах"
);
masc_unit!(
    UNIT_MBIT,
    "мегабит", "мегабита", "мегабиту", "мегабитом", "мегабите", "мегабит", "мегабитам", "мегабитами", "мегабитах"
);
masc_unit!(
    UNIT_GBIT,
    "гигабит", "гигабита", "гигабиту", "гигабитом", "гигабите", "гигабит", "гигабитам", "гигабитами", "гигабитах"
);
masc_unit!(
    UNIT_HZ,
    "герц", "герца", "герцу", "герцем", "герце", "герц", "герцам", "герцами", "герцах"
);
masc_unit!(
    UNIT_KHZ,
    "килогерц", "килогерца", "килогерцу", "килогерцем", "килогерце", "килогерц", "килогерцам", "килогерцами", "килогерцах"
);
masc_unit!(
    UNIT_MHZ,
    "мегагерц", "мегагерца", "мегагерцу", "мегагерцем", "мегагерце", "мегагерц", "мегагерцам", "мегагерцами", "мегагерцах"
);
masc_unit!(
    UNIT_GHZ,
    "гигагерц", "гигагерца", "гигагерцу", "гигагерцем", "гигагерце", "гигагерц", "гигагерцам", "гигагерцами", "гигагерцах"
);
masc_unit!(
    UNIT_KW,
    "киловатт", "киловатта", "киловатту", "киловаттом", "киловатте", "киловатт", "киловаттам", "киловаттами", "киловаттах"
);
masc_unit!(
    UNIT_W,
    "ватт", "ватта", "ватту", "ваттом", "ватте", "ватт", "ваттам", "ваттами", "ваттах"
);

// Scale nouns
fem_unit!(
    SCALE_THOUSAND,
    "тысяча", "тысячи", "тысяче", "тысячу", "тысячей", "тысяче", "тысяч", "тысячам", "тысячами", "тысячах"
);
masc_unit!(
    SCALE_MILLION,
    "миллион", "миллиона", "миллиону", "миллионом", "миллионе", "миллионов", "миллионам", "миллионами", "миллионах"
);
masc_unit!(
    SCALE_BILLION,
    "миллиард", "миллиарда", "миллиарду", "миллиардом", "миллиарде", "миллиардов", "миллиардам", "миллиардами", "миллиардах"
);

// Case order in all 6-element tables: [Nom, Gen, Dat, Acc, Ins, Prep]
const ZERO_CASES: [&str; 6] = ["ноль", "нуля", "нулю", "ноль", "нулём", "нуле"];

const ONE_MASC: [&str; 6] = ["один", "одного", "одному", "один", "одним", "одном"];
const ONE_FEM: [&str; 6] = ["одна", "одной", "одной", "одну", "одной", "одной"];
const ONE_NEUT: [&str; 6] = ["одно", "одного", "одному", "одно", "одним", "одном"];

const TWO_MASC: [&str; 6] = ["два", "двух", "двум", "два", "двумя", "двух"];
const TWO_FEM: [&str; 6] = ["две", "двух", "двум", "две", "двумя", "двух"];

const SMALL_3_TO_19: [[&str; 6]; 17] = [
    ["три", "трёх", "трём", "три", "тремя", "трёх"],
    ["четыре", "четырёх", "четырём", "четыре", "четырьмя", "четырёх"],
    ["пять", "пяти", "пяти", "пять", "пятью", "пяти"],
    ["шесть", "шести", "шести", "шесть", "шестью", "шести"],
    ["семь", "семи", "семи", "семь", "семью", "семи"],
    ["восемь", "восьми", "восьми", "восемь", "восемью", "восьми"],
    ["девять", "девяти", "девяти", "девять", "девятью", "девяти"],
    ["десять", "десяти", "десяти", "десять", "десятью", "десяти"],
    ["одиннадцать", "одиннадцати", "одиннадцати", "одиннадцать", "одиннадцатью", "одиннадцати"],
    ["двенадцать", "двенадцати", "двенадцати", "двенадцать", "двенадцатью", "двенадцати"],
    ["тринадцать", "тринадцати", "тринадцати", "тринадцать", "тринадцатью", "тринадцати"],
    ["четырнадцать", "четырнадцати", "четырнадцати", "четырнадцать", "четырнадцатью", "четырнадцати"],
    ["пятнадцать", "пятнадцати", "пятнадцати", "пятнадцать", "пятнадцатью", "пятнадцати"],
    ["шестнадцать", "шестнадцати", "шестнадцати", "шестнадцать", "шестнадцатью", "шестнадцати"],
    ["семнадцать", "семнадцати", "семнадцати", "семнадцать", "семнадцатью", "семнадцати"],
    ["восемнадцать", "восемнадцати", "восемнадцати", "восемнадцать", "восемнадцатью", "восемнадцати"],
    ["девятнадцать", "девятнадцати", "девятнадцати", "девятнадцать", "девятнадцатью", "девятнадцати"],
];

const TENS_20_TO_90: [[&str; 6]; 8] = [
    ["двадцать", "двадцати", "двадцати", "двадцать", "двадцатью", "двадцати"],
    ["тридцать", "тридцати", "тридцати", "тридцать", "тридцатью", "тридцати"],
    ["сорок", "сорока", "сорока", "сорок", "сорока", "сорока"],
    ["пятьдесят", "пятидесяти", "пятидесяти", "пятьдесят", "пятьюдесятью", "пятидесяти"],
    ["шестьдесят", "шестидесяти", "шестидесяти", "шестьдесят", "шестьюдесятью", "шестидесяти"],
    ["семьдесят", "семидесяти", "семидесяти", "семьдесят", "семьюдесятью", "семидесяти"],
    ["восемьдесят", "восьмидесяти", "восьмидесяти", "восемьдесят", "восемьюдесятью", "восьмидесяти"],
    ["девяносто", "девяноста", "девяноста", "девяносто", "девяноста", "девяноста"],
];

const HUNDREDS_100_TO_900: [[&str; 6]; 9] = [
    ["сто", "ста", "ста", "сто", "ста", "ста"],
    ["двести", "двухсот", "двумстам", "двести", "двумястами", "двухстах"],
    ["триста", "трёхсот", "трёмстам", "триста", "тремястами", "трёхстах"],
    ["четыреста", "четырёхсот", "четырёмстам", "четыреста", "четырьмястами", "четырёхстах"],
    ["пятьсот", "пятисот", "пятистам", "пятьсот", "пятьюстами", "пятистах"],
    ["шестьсот", "шестисот", "шестистам", "шестьсот", "шестьюстами", "шестистах"],
    ["семьсот", "семисот", "семистам", "семьсот", "семьюстами", "семистах"],
    ["восемьсот", "восьмисот", "восьмистам", "восемьсот", "восемьюстами", "восьмистах"],
    ["девятьсот", "девятисот", "девятистам", "девятьсот", "девятьюстами", "девятистах"],
];

fn triplet_to_words_case(n: u16, gender: Gender, case: Case, out: &mut Vec<&'static str>) {
    let ci = case.idx();
    let h = (n / 100) as usize;
    let rem = n % 100;
    if h > 0 {
        out.push(HUNDREDS_100_TO_900[h - 1][ci]);
    }
    if (10..20).contains(&rem) {
        out.push(SMALL_3_TO_19[(rem - 3) as usize][ci]);
        return;
    }
    let t = (rem / 10) as usize;
    let u = (rem % 10) as usize;
    if t >= 2 {
        out.push(TENS_20_TO_90[t - 2][ci]);
    }
    match u {
        0 => {}
        1 => match gender {
            Gender::Masculine => out.push(ONE_MASC[ci]),
            Gender::Feminine => out.push(ONE_FEM[ci]),
            Gender::Neuter => out.push(ONE_NEUT[ci]),
        },
        2 => match gender {
            Gender::Feminine => out.push(TWO_FEM[ci]),
            Gender::Masculine | Gender::Neuter => out.push(TWO_MASC[ci]),
        },
        3..=9 => out.push(SMALL_3_TO_19[u - 3][ci]),
        _ => {}
    }
}

pub(crate) fn integer_to_ru_words_case(n: u64, gender: Gender, case: Case) -> String {
    if n == 0 {
        return ZERO_CASES[case.idx()].to_string();
    }
    if n >= 1_000_000_000_000 {
        return digits_to_ru_words(&n.to_string());
    }

    let mut out: Vec<&'static str> = Vec::with_capacity(8);
    let billions = n / 1_000_000_000;
    let millions = (n / 1_000_000) % 1_000;
    let thousands = (n / 1_000) % 1_000;
    let units = (n % 1_000) as u16;

    if billions > 0 {
        triplet_to_words_case(billions as u16, Gender::Masculine, case, &mut out);
        out.push(SCALE_BILLION.pick(plural_form(billions), false, case));
    }

    if millions > 0 {
        triplet_to_words_case(millions as u16, Gender::Masculine, case, &mut out);
        out.push(SCALE_MILLION.pick(plural_form(millions), false, case));
    }

    if thousands > 0 {
        // Natural Russian drops redundant "одна/одной" before standalone thousand (1000 -> "тысяча").
        if thousands != 1 {
            triplet_to_words_case(thousands as u16, Gender::Feminine, case, &mut out);
        }
        out.push(SCALE_THOUSAND.pick(plural_form(thousands), false, case));
    }

    if units > 0 {
        triplet_to_words_case(units, gender, case, &mut out);
    }

    out.join(" ")
}

pub(crate) fn digits_to_ru_words(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| {
            c.to_digit(10)
                .map(|d| integer_to_ru_words_case(d as u64, Gender::Masculine, Case::Nom))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn integer_str_to_ru_words_case(
    raw: &str,
    gender: Gender,
    case: Case,
) -> (String, PluralForm, bool) {
    if raw.len() <= 12 {
        if let Ok(n) = raw.parse::<u64>() {
            let ends_in_scale = n > 0 && n % 1_000 == 0;
            return (
                integer_to_ru_words_case(n, gender, case),
                plural_form(n),
                ends_in_scale,
            );
        }
    }
    (digits_to_ru_words(raw), PluralForm::Many, false)
}

fn decimal_part_word(stem: &str, form: PluralForm, case: Case) -> String {
    let ending = if form == PluralForm::One {
        match case {
            Case::Nom => "ая",
            Case::Gen | Case::Dat | Case::Ins | Case::Prep => "ой",
            Case::Acc => "ую",
        }
    } else {
        match case {
            Case::Nom | Case::Gen | Case::Acc | Case::Prep => "ых",
            Case::Dat => "ым",
            Case::Ins => "ыми",
        }
    };
    format!("{stem}{ending}")
}

/// Returns true if `word` (lowercase Cyrillic) is a Russian cardinal/decimal/sign word emitted by this module.
pub(crate) fn is_numeral_word(word: &str) -> bool {
    if matches!(word, "плюс" | "минус") {
        return true;
    }
    if ZERO_CASES.contains(&word)
        || ONE_MASC.contains(&word)
        || ONE_FEM.contains(&word)
        || ONE_NEUT.contains(&word)
        || TWO_MASC.contains(&word)
        || TWO_FEM.contains(&word)
    {
        return true;
    }
    if SMALL_3_TO_19.iter().any(|row| row.contains(&word))
        || TENS_20_TO_90.iter().any(|row| row.contains(&word))
        || HUNDREDS_100_TO_900.iter().any(|row| row.contains(&word))
    {
        return true;
    }
    for u in [&SCALE_THOUSAND, &SCALE_MILLION, &SCALE_BILLION] {
        if [
            u.nom_sg, u.gen_sg, u.dat_sg, u.acc_sg, u.ins_sg, u.prep_sg, u.gen_pl, u.dat_pl,
            u.ins_pl, u.prep_pl,
        ]
        .contains(&word)
        {
            return true;
        }
    }
    for stem in ["цел", "десят", "сот", "тысячн"] {
        if let Some(end) = word.strip_prefix(stem) {
            if matches!(end, "ая" | "ой" | "ую" | "ых" | "ым" | "ыми") {
                return true;
            }
        }
    }
    false
}

pub(crate) fn decimal_to_ru_words_case(int_str: &str, frac_str: &str, case: Case) -> String {
    let frac_trimmed = frac_str.trim_end_matches('0');
    if frac_trimmed.is_empty() {
        return integer_str_to_ru_words_case(int_str, Gender::Masculine, case).0;
    }

    let (int_words, int_form, _) = integer_str_to_ru_words_case(int_str, Gender::Feminine, case);
    // Russian "ноль" always governs genitive plural "целых" in all cases ("к нулю целых...").
    let whole_word = if int_str.bytes().all(|b| b == b'0') {
        "целых".to_string()
    } else {
        decimal_part_word("цел", int_form, case)
    };

    let frac_len = frac_str.len();
    if frac_len <= 3 {
        let frac_val = frac_str.parse::<u64>().unwrap_or(0);
        let frac_words = integer_to_ru_words_case(frac_val, Gender::Feminine, case);
        let frac_form = plural_form(frac_val);
        let scale_stem = match frac_len {
            1 => "десят",
            2 => "сот",
            _ => "тысячн",
        };
        let scale = decimal_part_word(scale_stem, frac_form, case);
        format!("{int_words} {whole_word} {frac_words} {scale}")
    } else {
        format!("{int_words} {whole_word} {}", digits_to_ru_words(frac_str))
    }
}

pub(crate) fn format_number_in_case(
    num_str: &str,
    gender: Gender,
    case: Case,
) -> String {
    let normalized = num_str.replace(',', ".");
    if let Some((int_part, frac_part)) = normalized.split_once('.') {
        if frac_part.trim_end_matches('0').is_empty() {
            integer_str_to_ru_words_case(int_part, gender, case).0
        } else {
            decimal_to_ru_words_case(int_part, frac_part, case)
        }
    } else {
        integer_str_to_ru_words_case(&normalized, gender, case).0
    }
}

pub(crate) fn format_unit_in_case(
    sign: &str,
    num_str: &str,
    unit: &UnitForms,
    case: Case,
) -> String {
    let sign_word = match sign {
        "+" => "плюс ",
        "-" | "−" => "минус ",
        _ => "",
    };
    let normalized = num_str.replace(',', ".");
    if let Some((int_part, frac_part)) = normalized.split_once('.') {
        if frac_part.trim_end_matches('0').is_empty() {
            let (num_words, form, ends_in_scale) =
                integer_str_to_ru_words_case(int_part, unit.gender, case);
            let unit_word = unit.pick(form, ends_in_scale, case);
            format!("{sign_word}{num_words} {unit_word}{}", unit.suffix)
        } else {
            let num_words = decimal_to_ru_words_case(int_part, frac_part, case);
            // Russian decimals always take genitive singular of the unit.
            format!("{sign_word}{num_words} {}{}", unit.gen_sg, unit.suffix)
        }
    } else {
        let (num_words, form, ends_in_scale) =
            integer_str_to_ru_words_case(&normalized, unit.gender, case);
        let unit_word = unit.pick(form, ends_in_scale, case);
        format!("{sign_word}{num_words} {unit_word}{}", unit.suffix)
    }
}

pub(crate) fn format_range_unit_in_case(
    sign: &str,
    lo_str: Option<&str>,
    dash: Option<&str>,
    hi_str: &str,
    unit: &UnitForms,
    case: Case,
) -> String {
    if let (Some(lo), Some(d)) = (lo_str, dash) {
        let sign_word = match sign {
            "+" => "плюс ",
            "-" | "−" => "минус ",
            _ => "",
        };
        let lo_words = format_number_in_case(lo, unit.gender, case);
        let sep = if d == "-" { "-" } else { " — " };
        let hi_with_unit = format_unit_in_case("", hi_str, unit, case);
        format!("{sign_word}{lo_words}{sep}{hi_with_unit}")
    } else {
        format_unit_in_case(sign, hi_str, unit, case)
    }
}

// =========================================================================
// Ordinals (0..=9999) — parametric by Gender, Plural, and Case
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrdinalPattern {
    Hard,        // -ый / -ого / ...
    EndStressed, // -ой / -ого / ... (второй, шестой, седьмой, восьмой, сороковой, нулевой)
    SoftTret,    // третий / третьего / ...
}

fn ordinal_ending(pattern: OrdinalPattern, gender: Gender, plural: bool, case: Case) -> &'static str {
    let ci = case.idx();
    match pattern {
        OrdinalPattern::SoftTret => {
            if plural {
                ["ьи", "ьих", "ьим", "ьи", "ьими", "ьих"][ci]
            } else {
                match gender {
                    Gender::Masculine => ["ий", "ьего", "ьему", "ий", "ьим", "ьем"][ci],
                    Gender::Feminine => ["ья", "ьей", "ьей", "ью", "ьей", "ьей"][ci],
                    Gender::Neuter => ["ье", "ьего", "ьему", "ье", "ьим", "ьем"][ci],
                }
            }
        }
        OrdinalPattern::Hard | OrdinalPattern::EndStressed => {
            if plural {
                ["ые", "ых", "ым", "ые", "ыми", "ых"][ci]
            } else {
                match gender {
                    Gender::Masculine => {
                        let nom = if pattern == OrdinalPattern::EndStressed {
                            "ой"
                        } else {
                            "ый"
                        };
                        [nom, "ого", "ому", nom, "ым", "ом"][ci]
                    }
                    Gender::Feminine => ["ая", "ой", "ой", "ую", "ой", "ой"][ci],
                    Gender::Neuter => ["ое", "ого", "ому", "ое", "ым", "ом"][ci],
                }
            }
        }
    }
}

fn ordinal_stem(n: u64) -> (&'static str, OrdinalPattern) {
    match n {
        0 => ("нулев", OrdinalPattern::EndStressed),
        1 => ("перв", OrdinalPattern::Hard),
        2 => ("втор", OrdinalPattern::EndStressed),
        3 => ("трет", OrdinalPattern::SoftTret),
        4 => ("четвёрт", OrdinalPattern::Hard),
        5 => ("пят", OrdinalPattern::Hard),
        6 => ("шест", OrdinalPattern::EndStressed),
        7 => ("седьм", OrdinalPattern::EndStressed),
        8 => ("восьм", OrdinalPattern::EndStressed),
        9 => ("девят", OrdinalPattern::Hard),
        10 => ("десят", OrdinalPattern::Hard),
        11 => ("одиннадцат", OrdinalPattern::Hard),
        12 => ("двенадцат", OrdinalPattern::Hard),
        13 => ("тринадцат", OrdinalPattern::Hard),
        14 => ("четырнадцат", OrdinalPattern::Hard),
        15 => ("пятнадцат", OrdinalPattern::Hard),
        16 => ("шестнадцат", OrdinalPattern::Hard),
        17 => ("семнадцат", OrdinalPattern::Hard),
        18 => ("восемнадцат", OrdinalPattern::Hard),
        19 => ("девятнадцат", OrdinalPattern::Hard),
        20 => ("двадцат", OrdinalPattern::Hard),
        30 => ("тридцат", OrdinalPattern::Hard),
        40 => ("сороков", OrdinalPattern::EndStressed),
        50 => ("пятидесят", OrdinalPattern::Hard),
        60 => ("шестидесят", OrdinalPattern::Hard),
        70 => ("семидесят", OrdinalPattern::Hard),
        80 => ("восьмидесят", OrdinalPattern::Hard),
        90 => ("девяност", OrdinalPattern::Hard),
        100 => ("сот", OrdinalPattern::Hard),
        200 => ("двухсот", OrdinalPattern::Hard),
        300 => ("трёхсот", OrdinalPattern::Hard),
        400 => ("четырёхсот", OrdinalPattern::Hard),
        500 => ("пятисот", OrdinalPattern::Hard),
        600 => ("шестисот", OrdinalPattern::Hard),
        700 => ("семисот", OrdinalPattern::Hard),
        800 => ("восьмисот", OrdinalPattern::Hard),
        900 => ("девятисот", OrdinalPattern::Hard),
        1000 => ("тысячн", OrdinalPattern::Hard),
        2000 => ("двухтысячн", OrdinalPattern::Hard),
        3000 => ("трёхтысячн", OrdinalPattern::Hard),
        4000 => ("четырёхтысячн", OrdinalPattern::Hard),
        5000 => ("пятитысячн", OrdinalPattern::Hard),
        6000 => ("шеститысячн", OrdinalPattern::Hard),
        7000 => ("семитысячн", OrdinalPattern::Hard),
        8000 => ("восьмитысячн", OrdinalPattern::Hard),
        9000 => ("девятитысячн", OrdinalPattern::Hard),
        _ => ("сот", OrdinalPattern::Hard),
    }
}

/// Formats an ordinal `0..=9999` in the requested gender, number, and grammatical case.
pub(crate) fn ordinal_to_ru_words(
    n: u64,
    gender: Gender,
    plural: bool,
    case: Case,
) -> Option<String> {
    if n > 9999 {
        return None;
    }
    let (prefix_val, tail_val) = if n == 0 || n % 1000 == 0 {
        (0, n)
    } else if n % 100 == 0 {
        (n - (n % 1000), n % 1000)
    } else {
        let mod100 = n % 100;
        if (10..=20).contains(&mod100) || mod100 % 10 == 0 {
            (n - mod100, mod100)
        } else {
            (n - (n % 10), n % 10)
        }
    };

    let (stem, pattern) = ordinal_stem(tail_val);
    let ending = ordinal_ending(pattern, gender, plural, case);
    if prefix_val > 0 {
        let prefix = integer_to_ru_words_case(prefix_val, Gender::Masculine, Case::Nom);
        Some(format!("{prefix} {stem}{ending}"))
    } else {
        Some(format!("{stem}{ending}"))
    }
}
