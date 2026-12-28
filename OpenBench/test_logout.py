from django.contrib.auth.models import User
from django.test import Client, TestCase, override_settings


@override_settings(ALLOWED_HOSTS=['*'], SECURE_SSL_REDIRECT=False)
class SignOut(TestCase):
    """A link, a prefetch or an image on another page signs nobody out."""

    def setUp(self):
        self.client.force_login(User.objects.create_user('someone', password='not-a-real-one'))

    def signed_in(self):
        return '_auth_user_id' in self.client.session

    def test_an_address_opens_a_page_with_a_button(self):
        page = self.client.get('/logout/?next=/atomicdb/queue/')
        self.assertEqual(page.status_code, 200)
        self.assertContains(page, 'value="Sign out"')
        self.assertContains(page, '<input type="hidden" name="next" value="/atomicdb/queue/">', html=True)
        self.assertTrue(self.signed_in())

    def test_the_button_signs_out_and_goes_back(self):
        answer = self.client.post('/logout/', {'next': '/atomicdb/queue/'})
        self.assertRedirects(answer, '/atomicdb/queue/', fetch_redirect_response=False)
        self.assertFalse(self.signed_in())

    def test_a_next_of_another_site_is_ignored(self):
        self.assertNotContains(self.client.get('/logout/?next=//evil.example'), 'evil.example')
        answer = self.client.post('/logout/', {'next': 'https://evil.example/'})
        self.assertRedirects(answer, '/index/', fetch_redirect_response=False)

    def test_a_form_of_another_site_is_refused(self):
        client = Client(enforce_csrf_checks=True)
        client.force_login(User.objects.get(username='someone'))
        self.assertEqual(client.post('/logout/').status_code, 403)
        self.assertIn('_auth_user_id', client.session)