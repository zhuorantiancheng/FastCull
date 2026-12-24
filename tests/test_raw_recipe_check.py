"""Check camera white balance separately from inactive XMP slider values."""
import unittest

from scripts.raw_recipe_check import CRS, verify_balance


class RecipeBalanceTests(unittest.TestCase):
    def setUp(self):
        self.edit = dict(kind='drag', recipe_session=2, recipe_revision=3,
                         temperature='5068', tint='6')
        self.xmp = {CRS + 'WhiteBalance': 'As Shot', CRS + 'Temperature': '4950',
                    CRS + 'Tint': '+12'}
        self.scene = dict(recipe_session=2, recipe_revision=1,
                          wb_temperature=5067.949, wb_tint=5.789)

    def test_effective_balance_and_untouched_as_shot_fields_are_both_required(self):
        previous = (self.scene, self.xmp)
        verify_balance(self.edit, dict(self.xmp), previous)
        for changed in (dict(temperature='4950'), dict(tint='12'),
                        dict(recipe_session=7), dict(recipe_revision=0)):
            with self.subTest(changed=changed), self.assertRaises(AssertionError):
                verify_balance({**self.edit, **changed}, self.xmp, previous)
        for key in ('Temperature', 'Tint'):
            with self.subTest(key=key), self.assertRaises(AssertionError):
                verify_balance(self.edit, {**self.xmp, CRS + key: '0'}, previous)
        with self.assertRaises(AssertionError):
            verify_balance(self.edit, self.xmp, None)

    def test_explicit_balance_edit_must_match_the_active_custom_fields(self):
        edit = {**self.edit, 'kind': 'drag-final-wb', 'temperature': '4950', 'tint': '12'}
        custom = {**self.xmp, CRS + 'WhiteBalance': 'Custom'}
        verify_balance(edit, custom, None)
        with self.assertRaises(AssertionError):
            verify_balance(edit, self.xmp, (self.scene, self.xmp))
        with self.assertRaises(AssertionError):
            verify_balance({**edit, 'tint': '6'}, custom, None)
