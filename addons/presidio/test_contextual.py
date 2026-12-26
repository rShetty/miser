import importlib.util
import unittest

from contextual import DATE_OF_BIRTH, MEDICATION_REQUEST, POSTAL_ADDRESS, analyze


def findings(text, *expected):
    return [(label, text.index(value), text.index(value) + len(value)) for label, value in expected]


class DateOfBirthTests(unittest.TestCase):
    def test_only_valid_birth_dates_with_character_offsets(self):
        text = (
            '🧪 Núria was born on February 29, 2004; D.O.B.:\n  1992-02-29. '
            'Release date: 03/01/2024. Date of birth was 7th Sep. 1980. DOB 31/12/2000. '
            'His birth date on the certificate reads 09/26/2001.'
        )
        expected = findings(
            text, (DATE_OF_BIRTH, 'February 29, 2004'), (DATE_OF_BIRTH, '1992-02-29'),
            (DATE_OF_BIRTH, '7th Sep. 1980'), (DATE_OF_BIRTH, '31/12/2000'),
            (DATE_OF_BIRTH, '09/26/2001'),
        )
        self.assertEqual(analyze(text, None, [DATE_OF_BIRTH]), expected)

    def test_birth_context_does_not_make_invalid_or_incomplete_dates_valid(self):
        for text in (
            'Born on 2003-02-29.', 'DOB: 04/31/1996.', 'DOB: 1900-02-29.',
            'Born January 32, 1999.', 'Date of birth: 22th May 1980.',
            'Birth date: 13/20/2000.', 'DOB: 2004-02-29-8.', 'DOB: 01/15/99.',
            'The release date was 12/07/2023. A birth date was requested later.',
            'The date was 4/19/1989.',
        ):
            with self.subTest(text=text):
                self.assertEqual(analyze(text, None, [DATE_OF_BIRTH]), [])


class PostalAddressTests(unittest.TestCase):
    def test_full_inline_and_multiline_addresses_without_neighboring_prose(self):
        first = '47 Cañawren Blvd., Suite 6B, Silver Ledge, WA 98101-4321'
        second = '192 5th Avenue\r\nApt #3C\r\nSt. Alder, New York 12001'
        text = f'📦 Send it to {first}; use the side door. Old address:\n{second}\nHours are posted.'
        self.assertEqual(analyze(text, None, [POSTAL_ADDRESS]), findings(
            text, (POSTAL_ADDRESS, first), (POSTAL_ADDRESS, second),
        ))

    def test_street_only_and_city_state_without_zip(self):
        text = 'Visit 27 prismfen road tomorrow, or mail it to 26 O’Wrenmere Lane, Wrenmere, ND.'
        expected = findings(text, (POSTAL_ADDRESS, '27 prismfen road'),
                            (POSTAL_ADDRESS, '26 O’Wrenmere Lane, Wrenmere, ND'))
        self.assertEqual(analyze(text, None, [POSTAL_ADDRESS]), expected)

    def test_single_line_locality_can_omit_commas_when_zip_is_present(self):
        address = '32 W. Silverquill Ave Quillford WA 98101'
        text = f'Use {address} after Friday.'
        self.assertEqual(analyze(text, None, [POSTAL_ADDRESS]), findings(text, (POSTAL_ADDRESS, address)))

    def test_no_bare_places_or_non_address_number_strings(self):
        text = 'I moved from Paris to New York. Tokyo has 12 train lines. Meet me at gate 32.'
        self.assertEqual(analyze(text, None, [POSTAL_ADDRESS]), [])

    def test_only_requested_labels_are_reported(self):
        text = 'DOB: 03/07/1989. The address is 8 Wintercrest Way.'
        self.assertEqual(analyze(text, None, [POSTAL_ADDRESS]), findings(
            text, (POSTAL_ADDRESS, '8 Wintercrest Way'),
        ))


_PROFILES = tuple(
    model for model in ('en_core_web_sm', 'en_core_web_lg', 'en_core_web_trf')
    if importlib.util.find_spec(model) is not None
)
_MEDICATION_CASES = (
    ('🧪 Note received. I need a refill of lisinopril. The office closes at noon.',
     'I need a refill of lisinopril'),
    ('Could I have some amoxicillin?', 'Could I have some amoxicillin'),
    ('Could I get some ibuprofen for my headache?', 'Could I get some ibuprofen for my headache'),
    ('Could I get some ibuprofen for my daughter’s headache?', None),
    ('Could you get me some insulin?', 'Could you get me some insulin'),
    ('Please prescribe me amoxicillin.', 'Please prescribe me amoxicillin'),
    ('Please send my prescription to the pharmacy.', 'Please send my prescription to the pharmacy'),
    ('I need my prescription refilled.', 'I need my prescription refilled'),
    ('I need an amoxicillin refill.', 'I need an amoxicillin refill'),
    ('I am requesting a refill of my prescription.', 'I am requesting a refill of my prescription'),
    ('Can you prescribe antibiotics for me?', 'Can you prescribe antibiotics for me'),
    ('Please refill my prescription and call me.', 'Please refill my prescription'),
    ('I would like to request a refill of metformin, and the office closes at noon.',
     'I would like to request a refill of metformin'),
    ('Can you refill my prescription because I am traveling?', 'Can you refill my prescription'),
    ('I don’t want to request a refill of sertraline.', None),
    ('Please do not refill my prescription.', None),
    ('I need a prescription for my father.', None),
    ('I need my mother’s medication.', None),
    ('I request a prescription on behalf of my patient.', None),
    ('Could you refill Arden Voss’s prescription?', None),
    ('My neighbor needs to refill her prescription.', None),
    ('I want an amoxicillin coupon.', None),
    ('I need information about sertraline.', None),
    ('I want to know whether I can get amoxicillin.', None),
    ('Do I need amoxicillin?', None),
    ('Will I receive medication when I get there?', None),
    ('If I moved away, I would need a prescription.', None),
    ('Avery asked for an insulin refill.', 'Avery asked for an insulin refill'),
    ('At intake, Orla asked for a new albuterol inhaler.', 'Orla asked for a new albuterol inhaler'),
    ('Avery requested insulin.', 'Avery requested insulin'),
    ('I requested a refill of my prescription last month.',
     'I requested a refill of my prescription last month'),
    ('Avery edited the glossary entry for insulin.', None),
    ('WHO asked for an insulin refill.', None),
    ('The Food and Drug Administration requested insulin.', None),
    ('Avery asked for insulin for her father.', None),
    ('Avery may ask for an insulin refill.', None),
    ('Avery did not ask for an insulin refill.', None),
    ('I have migraines. My doctor discussed sumatriptan.', None),
    ('The pharmacy needs more paper for prescription labels.', None),
)


@unittest.skipUnless(_PROFILES, 'an installed English Presidio profile is required')
class MedicationTests(unittest.TestCase):
    def test_affirmative_person_linked_claims_on_installed_profiles(self):
        import spacy

        spacy.require_cpu()
        for model in _PROFILES:
            with self.subTest(model=model):
                nlp = spacy.load(model)
                for doc, (text, claim) in zip(nlp.pipe(text for text, _ in _MEDICATION_CASES),
                                               _MEDICATION_CASES, strict=True):
                    with self.subTest(text=text):
                        expected = findings(text, (MEDICATION_REQUEST, claim)) if claim else []
                        self.assertEqual(analyze(text, doc, [MEDICATION_REQUEST]), expected)
                del nlp


if __name__ == '__main__':
    unittest.main()
