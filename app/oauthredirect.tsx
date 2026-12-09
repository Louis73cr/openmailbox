import { useEffect } from 'react';
import { useRouter } from 'expo-router';

/**
 * `openmailbox://oauthredirect` (deviceSync.OIDC_REDIRECT_URI): the auth session reads the code from
 * the link; when the router also opens it (Android), step back to where the sign-in started.
 */
export default function OAuthRedirect() {
  const router = useRouter();
  useEffect(() => {
    if (router.canGoBack()) router.back();
    else router.replace('/settings/devices');
  }, [router]);
  return null;
}
