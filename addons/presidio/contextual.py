"""Local US English context rules; all returned offsets index the original text."""

from datetime import date
import re


DATE_OF_BIRTH = "date_of_birth"
POSTAL_ADDRESS = "postal_address"
MEDICATION_REQUEST = "medication_request"

_MONTHS = {
    name: month
    for month, names in enumerate((
        ("jan", "january"), ("feb", "february"), ("mar", "march"), ("apr", "april"),
        ("may",), ("jun", "june"), ("jul", "july"), ("aug", "august"),
        ("sep", "sept", "september"), ("oct", "october"), ("nov", "november"),
        ("dec", "december"),
    ), 1)
    for name in names
}
_MONTH = rf"(?:{'|'.join(_MONTHS)})\.?"
_DAY = r"[0-9]{1,2}(?:st|nd|rd|th)?"
_YEAR = r"[0-9]{4}"
_BIRTH_DATE = re.compile(
    r"\b(?:(?:d\.?o\.?b|date[ \t]+of[ \t]+birth|birth[ \t]*date)\b\.?"
    r"(?:[ \t]+(?:(?:on|in)[ \t]+(?:a|the|my|his|her|their)[ \t]+"
    r"(?:[a-z]+[ \t]+){0,2}(?:certificate|record|form|file|profile|document|card|application)s?[ \t]+)?"
    r"(?:is|was|reads|says|as|(?:listed|recorded|shown)[ \t]+as))?"
    r"|born\b(?:[ \t]+on)?)"
    r"[ \t]*[:=]?[ \t]*(?:\r?\n[ \t]*)?"
    rf"(?P<date>(?:{_YEAR}-[0-9]{{2}}-[0-9]{{2}}|"
    rf"[0-9]{{1,2}}(?P<sep>[/.-])[0-9]{{1,2}}(?P=sep){_YEAR}|"
    rf"(?P<month_first>{_MONTH})[ \t]+(?P<day_second>{_DAY}),?[ \t]+(?P<year_last>{_YEAR})|"
    rf"(?P<day_first>{_DAY})[ \t]+(?P<month_second>{_MONTH}),?[ \t]+(?P<year_second>{_YEAR})))"
    r"(?![\w/-]|\.[0-9])",
    re.IGNORECASE,
)


def _birth_dates(text):
    for match in _BIRTH_DATE.finditer(text):
        month_name = match['month_first'] or match['month_second']
        if month_name:
            day_text = (match['day_first'] or match['day_second']).lower()
            ordinal = day_text[-2:] if day_text[-1].isalpha() else ''
            day = int(day_text[:-2] if ordinal else day_text)
            suffix = 'th' if 11 <= day % 100 <= 13 else {1: 'st', 2: 'nd', 3: 'rd'}.get(day % 10, 'th')
            if ordinal and ordinal != suffix:
                continue
            month = _MONTHS[month_name.lower().rstrip('.')]
            year = int(match['year_last'] or match['year_second'])
        elif match['sep']:
            month, day, year = map(int, match['date'].split(match['sep']))
            # Recognize a day-first form when it cannot be a US month-first
            # form. The recognizer returns a span, not a normalized date.
            if month > 12:
                month, day = day, month
        else:
            year, month, day = map(int, match['date'].split('-'))
        try:
            date(year, month, day)
        except ValueError:
            continue
        yield (DATE_OF_BIRTH, *match.span('date'))


_US_STATES = (
    "Alabama|Alaska|Arizona|Arkansas|California|Colorado|Connecticut|Delaware|District of Columbia|"
    "Florida|Georgia|Hawaii|Idaho|Illinois|Indiana|Iowa|Kansas|Kentucky|Louisiana|Maine|Maryland|"
    "Massachusetts|Michigan|Minnesota|Mississippi|Missouri|Montana|Nebraska|Nevada|New Hampshire|"
    "New Jersey|New Mexico|New York|North Carolina|North Dakota|Ohio|Oklahoma|Oregon|Pennsylvania|"
    "Rhode Island|South Carolina|South Dakota|Tennessee|Texas|Utah|Vermont|Virginia|Washington|"
    "West Virginia|Wisconsin|Wyoming"
)
_STATE_CODES = (
    "AL|AK|AZ|AR|CA|CO|CT|DE|DC|FL|GA|HI|ID|IL|IN|IA|KS|KY|LA|ME|MD|MA|MI|MN|"
    "MS|MO|MT|NE|NV|NH|NJ|NM|NY|NC|ND|OH|OK|OR|PA|RI|SC|SD|TN|TX|UT|VT|VA|WA|WV|WI|WY"
)
_STREET_SUFFIX = (
    "street|st|avenue|ave|road|rd|boulevard|blvd|drive|dr|lane|ln|court|ct|circle|cir|"
    "way|place|pl|terrace|ter|trail|trl|parkway|pkwy|highway|hwy|square|sq|loop|alley|"
    "aly|crossing|xing|crescent|cres"
)
_WORD = r"[^\W\d_][^\W_]*(?:[’'\-][^\W_]+)*"
_CITY_WORD = rf"(?:{_WORD}|(?i:st|ste|ft)\.)"
_STREET_WORD = rf"(?:{_CITY_WORD}|(?i:n|s|e|w|ne|nw|se|sw)\.|[0-9]{{1,3}}(?i:st|nd|rd|th))"
_LINE = r"[ \t]*(?:,[ \t]*(?:\r?\n[ \t]*)?|\r?\n[ \t]*)"
_SEPARATOR = rf"(?:{_LINE}|[ \t]+)"
_UNIT = r"(?i:(?:apartment|apt|suite|ste|unit|floor|fl|room|rm)\.?[ \t]+#?[ \t]*|#[ \t]*)"
_UNIT_ID = r"(?:[0-9][A-Za-z0-9-]{0,7}|[A-Za-z](?:-?[0-9]{1,6})?)(?![\w-])"
_ZIP = r"(?!00000)[0-9]{5}(?:-[0-9]{4})?(?![\w-])"
_ADDRESS = re.compile(
    rf"(?<![\w/-])[0-9]{{1,6}}[A-Za-z]?[ \t]+(?:{_STREET_WORD}[ \t]+){{1,6}}?"
    rf"(?i:{_STREET_SUFFIX})(?![\w'’/-])"
    r"(?:[ \t]+(?:NE|NW|SE|SW|N|S|E|W)\b)?"
    rf"(?:\.?{_SEPARATOR}{_UNIT}{_UNIT_ID})?"
    # Without a comma or a line break after the street/unit, require a ZIP to
    # distinguish a locality suffix from ordinary prose following the street.
    rf"(?:\.?(?:(?P<locality_sep>{_LINE})|[ \t]+){_CITY_WORD}(?:[ \t]+{_CITY_WORD}){{0,4}}"
    rf"{_SEPARATOR}(?:{_STATE_CODES}|(?i:{_US_STATES}))(?!\w)"
    rf"(?(locality_sep)(?:{_SEPARATOR}{_ZIP}|(?!{_SEPARATOR}[0-9]))|{_SEPARATOR}{_ZIP}))?"
)


# Requests written by the patient or recipient. Generic nouns and a bounded set
# of common medication names are lexical evidence, never standalone findings.
_MEDICATION = frozenset("""
    medication medicine prescription antibiotic antidepressant antifungal antihistamine
    antiviral inhaler insulin pill steroid vaccine
    acetaminophen albuterol amlodipine amoxicillin aspirin atorvastatin azithromycin
    cetirizine ciprofloxacin doxycycline escitalopram fluoxetine gabapentin ibuprofen
    levothyroxine lisinopril losartan metformin naproxen omeprazole ondansetron
    oxycodone penicillin prednisone sertraline simvastatin sumatriptan tramadol
    tylenol vicodin warfarin xanax zoloft
""".split())
_MEDICATION_OBJECT = _MEDICATION | {"dose", "refill", "supply"}
_DESIRE = frozenset({"need", "want", "request", "like"})
_ACTION = frozenset({"dispense", "get", "give", "order", "prescribe", "refill", "renew", "send", "write"})
_ACQUIRE = frozenset({"get", "have", "receive"})
_PREDICATES = _DESIRE | _ACTION | _ACQUIRE | {"ask"}
_COMPLEMENTS = _ACTION | _ACQUIRE | {"request"}
_ACQUIRE_MODAL = frozenset({"can", "could", "may"})
_REQUEST_MODAL = _ACQUIRE_MODAL | {"would", "will"}
_OBJECT = frozenset({"dobj", "obj", "attr"})
_SUBJECT = frozenset({"nsubj", "nsubjpass"})
_SELF = frozenset({"i", "me", "my", "myself", "we", "us", "our", "ourselves"})
_INDIRECT = frozenset({"dative", "iobj"})
_RECIPIENT = _INDIRECT | {"poss"}
_FAMILY = frozenset("child daughter son father mother parent sister brother husband wife partner friend patient".split())
_INDICATION = frozenset("allergy cough cramp fever headache infection migraine nausea pain rash".split())
_CONDITIONAL = frozenset({"if", "unless", "whether"})
_NONASSERTIVE = _CONDITIONAL | {"never", "no", "not", "n't", "n’t", "without"}


def _lemma(token):
    return token.lemma_.lower()


def _asserted(tokens):
    return not any(token.dep_ == "neg" or token.lower_ in _NONASSERTIVE for token in tokens)


def _first_person(possessor):
    # “my father's” is keyed by father, not by its first-person modifier.
    return possessor.lower_ in _SELF


def _roles(token, *, target_prep=None):
    """Return (self-link, possible third party) from local syntactic roles."""
    own = other = False
    for child in token.children:
        if child == target_prep:
            continue
        if child.dep_ == "prep" and child.lower_ == "on" and any(
            obj.dep_ == "pobj" and obj.lower_ == "behalf" for obj in child.children
        ):
            other = True
        elif child.dep_ in {"prep", "dative"} and child.lower_ in {"for", "to"}:
            if not _asserted(child.children):
                other = True
                continue
            for obj in child.children:
                if obj.dep_ not in {"pobj", "obj"}:
                    continue
                if _first_person(obj):
                    own = True
                elif child.lower_ == "for":
                    # Known indications and medication names are not people.
                    # An unfamiliar “for …” is not evidence of a self-request.
                    if _lemma(obj) not in _MEDICATION | _INDICATION or any(
                        dependent.dep_ == "poss" and not _first_person(dependent)
                        for dependent in obj.children
                    ):
                        other = True
                elif obj.pos_ == "PRON" or obj.ent_type_ == "PERSON" or _lemma(obj) in _FAMILY:
                    other = True
        elif child.dep_ in _RECIPIENT or child.dep_ in _OBJECT and child.pos_ == "PRON":
            if _first_person(child):
                own = True
            else:
                other = True
    return own, other


def _medication_object(token):
    """Return (medication evidence, self-link) for a bounded noun phrase."""
    lemma = _lemma(token)
    if lemma not in _MEDICATION_OBJECT:
        return False, False
    own, other = _roles(token)
    if other or not _asserted(token.children):
        return False, False
    evidence = lemma in _MEDICATION
    for child in token.children:
        if child.dep_ in {"amod", "compound"} and _lemma(child) in _MEDICATION:
            evidence = True
        if child.dep_ == "prep" and child.lower_ in {"of", "for"}:
            for obj in child.children:
                if obj.dep_ not in {"pobj", "obj"} or _lemma(obj) not in _MEDICATION:
                    continue
                obj_own, obj_other = _roles(obj)
                if obj_other or not _asserted(obj.children):
                    return False, False
                evidence = True
                own |= obj_own
    return evidence, own


def _medication_target(predicate, *, require_self, depth=2):
    own, other = _roles(predicate)
    if other or not _asserted(predicate.children):
        return False
    require_self = require_self and not own
    for child in predicate.children:
        if child.dep_ in _OBJECT:
            evidence, obj_own = _medication_object(child)
            if evidence and (obj_own or not require_self):
                return True
        if depth and child.dep_ == "xcomp" and _lemma(child) in _COMPLEMENTS:
            if _medication_target(child, require_self=require_self, depth=depth - 1):
                return True
        if child.dep_ in {"ccomp", "xcomp"} and _lemma(child) in {"refill", "renew"}:
            # “I need my prescription refilled”: the drug phrase is parsed
            # as subject of the dependent refill, rather than object of need.
            child_own, child_other = _roles(child)
            if child_other or not _asserted(child.children):
                continue
            for subject in child.children:
                if subject.dep_ in _SUBJECT:
                    evidence, obj_own = _medication_object(subject)
                    if evidence and (obj_own or child_own or not require_self):
                        return True
    return False


def _ask_for_medication(predicate):
    if not _asserted(predicate.children):
        return False
    for child in predicate.children:
        if child.dep_ == "prep" and child.lower_ == "for" and _asserted(child.children):
            if any(obj.dep_ in {"pobj", "obj"} and _medication_object(obj)[0] for obj in child.children):
                _, other = _roles(predicate, target_prep=child)
                if not other:
                    return True
    return False


def _named_requester(subject):
    if subject.ent_type_ == "PERSON":
        return True
    if subject.pos_ != "PROPN" or not subject.is_title or not subject.is_alpha:
        return False
    if not subject.ent_type_:
        return True
    # Small and large sometimes label a lone given name ORG in short requests.
    # Accept that ambiguity only for a single name-shaped token; do not treat
    # an acronym or an explicitly multi-word organization as a person.
    return (subject.ent_type_ == "ORG" and subject.ent_iob_ == "B"
            and subject.doc[subject.i + 1].ent_iob_ != "I")


def _request_predicate(token):
    if token.pos_ != "VERB" or token.dep_ not in {"ROOT", "conj"}:
        return False
    lemma = _lemma(token)
    if lemma not in _PREDICATES:
        return False
    subject = next((child for child in token.children if child.dep_ in _SUBJECT), None)
    if subject is not None and any(child.dep_ == "conj" for child in subject.children):
        return False
    aux = next((child for child in token.children if child.dep_ == "aux"), None)
    inverted = aux is not None and subject is not None and aux.i < subject.i
    self_subject = subject is not None and _first_person(subject)
    if lemma in {"ask", "request"}:
        if (subject is None or subject.dep_ != "nsubj" or subject.i >= token.i
                or inverted or (aux is not None and aux.tag_ == "MD")):
            return False
        # Name the requester only; this does not establish who takes the drug.
        if not self_subject and not _named_requester(subject):
            return False
        if lemma == "ask":
            return _ask_for_medication(token)
        return _medication_target(token, require_self=False)
    if lemma in _DESIRE and self_subject and not inverted:
        if lemma == "like":
            if aux is None or aux.lower_ not in {"would", "'d", "’d"}:
                return False
        elif token.tag_ in {"VBD", "VBN"} or (aux is not None and aux.tag_ in {"MD", "VBD"}):
            return False
        return _medication_target(token, require_self=False)
    if lemma in _ACQUIRE and self_subject and inverted and _lemma(aux) in _ACQUIRE_MODAL:
        return _medication_target(token, require_self=False)
    if lemma in _ACTION and token.tag_ == "VB" and (
        (inverted and subject.lower_ == "you" and _lemma(aux) in _REQUEST_MODAL)
        or (subject is None and token.dep_ == "ROOT")
    ):
        return _medication_target(token, require_self=True)
    return False


def _request_span(predicate):
    # Exclude sibling claims and adjunct clauses, including diagnostic reasons.
    # Token subtrees are projected back onto the original text and only exterior
    # punctuation is dropped.
    doc = predicate.doc
    left, right = predicate.left_edge.i, predicate.right_edge.i + 1
    for child in predicate.children:
        child_end = child.right_edge.i + 1
        if child.dep_ == "prep" and child_end < predicate.i and doc[child_end].text == ",":
            left = max(left, child_end + 1)
        if child.dep_ in {"advcl", "conj", "parataxis"}:
            if child.i < predicate.i:
                left = max(left, child.right_edge.i + 1)
            else:
                right = min(right, child.left_edge.i)
    while left < predicate.i and (doc[left].dep_ == "cc" or not any(char.isalnum() for char in doc[left].text)):
        left += 1
    while right > predicate.i + 1 and (doc[right - 1].is_punct or doc[right - 1].is_space or doc[right - 1].dep_ == "cc"):
        right -= 1
    return doc[left].idx, doc[right - 1].idx + len(doc[right - 1])


def _medication_requests(doc):
    for token in doc:
        if not _request_predicate(token):
            continue
        if token.dep_ == "conj" and not _asserted(token.head.children):
            continue
        # Conditional asks and hypothetical examples are not actual requests.
        if any(
            child.dep_ == "advcl" and any(word.lower_ in _CONDITIONAL for word in child.children)
            for child in token.children
        ):
            continue
        yield (MEDICATION_REQUEST, *_request_span(token))


def analyze(text, doc, labels):
    """Return requested (label, start, end) tuples with half-open character offsets.

    Only medication analysis consumes the English spaCy Doc; callers may pass
    None when scanning just for birth dates and US postal addresses.
    """
    findings = []
    if DATE_OF_BIRTH in labels:
        findings.extend(_birth_dates(text))
    if POSTAL_ADDRESS in labels:
        findings.extend((POSTAL_ADDRESS, *match.span()) for match in _ADDRESS.finditer(text))
    if MEDICATION_REQUEST in labels:
        findings.extend(_medication_requests(doc))
    return findings
