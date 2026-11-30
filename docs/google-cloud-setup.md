# Créer son client OAuth Google (une seule fois, gratuit)

Lokal Drive utilise **ton propre** projet Google Cloud. Aucun compte de facturation n'est nécessaire : l'API Drive est gratuite.

## Recommandé : audience « Personnel »

D'après l'aide Google (*Manage App Audience*), une app en audience **Personnel** ne demande ni validation ni publication. Elle n'affiche pas l'écran « application non validée », n'a pas de plafond d'utilisateurs, et ses jetons n'expirent pas au bout de 7 jours. En contrepartie, seul le compte qui a créé le projet peut se connecter. C'est exactement le cas d'usage d'un outil personnel.

> ⚠️ Le type d'audience **ne peut plus être changé** ensuite. Si ton projet actuel est déjà en « Externe », crée un **nouveau projet**.

1. Ouvrir <https://console.cloud.google.com/> **avec le compte Google dont tu synchronises le Drive**, puis créer un projet (par exemple « Lokal Drive »).
2. **API et services → Bibliothèque** → « Google Drive API » → **Activer**.
3. **Google Auth Platform → Commencer** :
   - nom de l'application : `Lokal Drive` ; e-mail d'assistance : ton adresse ;
   - audience : **Personnel** *(si l'option n'apparaît pas, voir plus bas)* ;
   - coordonnées : ton adresse.
   Inutile d'ajouter un logo ou des liens : le branding n'est vérifié que pour les apps externes en production.
4. **Clients → Créer un client** → type **Application de bureau** → Créer.
5. Lancer la connexion. La commande demande l'ID client, puis le code secret (saisi sans affichage, il ne finit donc pas dans l'historique du shell) :

   ```bash
   lokaldrive login
   ```

   En usage non interactif, on peut passer `--client-id` / `--client-secret`, ou les variables `LOKALDRIVE_CLIENT_ID` / `LOKALDRIVE_CLIENT_SECRET`.

Le navigateur s'ouvre. Une fois l'accès accordé, le client et le jeton sont rangés dans le trousseau système, et les `login` suivants ne redemandent rien. `lokaldrive logout` le révoque et l'efface.

## Si « Personnel » n'est pas proposé : audience « Externe »

- En mode **Test** (ajoute ton adresse dans *Audience → Utilisateurs test*), tout fonctionne, mais Google invalide le jeton **tous les 7 jours** : il faudra relancer `lokaldrive login`.
- Le passage en **Production** exige que la page *Branding* soit complète : page d'accueil, règles de confidentialité et domaines autorisés. Une fois publiée sans validation, l'app affiche un écran d'avertissement et elle est plafonnée à 100 utilisateurs sur toute la vie du projet.
