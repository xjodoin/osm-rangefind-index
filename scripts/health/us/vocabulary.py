from professions import TERMS, SPECIALISTS
from registry import CREDENTIALS

VOCAB = dict(TERMS)
VOCAB.update(
    {
        "clinic": ("Clinic", "Clinique", "medical center centre medical"),
        "hospital": ("Hospital", "Hôpital", "hospital centre hospitalier"),
        "provider": ("Healthcare professional", "Professionnel de la santé", "provider"),
        "nurse_anesthetist": ("Nurse anesthetist", "Infirmière anesthésiste", "CRNA"),
        "anesthesia_assistant": (
            "Anesthesiology assistant",
            "Assistant en anesthésiologie",
            "",
        ),
        "clinical_nurse": (
            "Clinical nurse specialist",
            "Infirmière clinicienne spécialisée",
            "CNS",
        ),
        "epilepsy": ("Epileptology", "Épileptologie", "epileptologist épileptologue"),
        "hand": ("Hand surgery", "Chirurgie de la main", "hand surgeon"),
        "neuropsychiatry": (
            "Neuropsychiatry",
            "Neuropsychiatrie",
            "neuropsychiatrist neuropsychiatre",
        ),
        "orofacial": ("Orofacial pain", "Douleur orofaciale", ""),
        "hyperbaric": (
            "Undersea and hyperbaric medicine",
            "Médecine hyperbare et de plongée",
            "",
        ),
        "hematology_oncology": (
            "Hematology and oncology",
            "Hématologie et oncologie",
            "hematologist oncologist hématologue oncologue",
        ),
        "vascular": ("Peripheral vascular disease", "Maladie vasculaire périphérique", ""),
        "dental_anesthesia": ("Dental anesthesiology", "Anesthésiologie dentaire", ""),
    }
)
MAP = dict(
    advanced_heart_failure_and_transplant_cardiology="advanced_heart_failure",
    adult_congenital_heart_disease="cardiology",
    allergy_immunology="allergy_and_immunology",
    anesthesiology_assistant="anesthesia_assistant",
    cardiovascular_disease="cardiology",
    certified_clinical_nurse_specialist="clinical_nurse",
    certified_nurse_midwife="midwife",
    certified_registered_nurse_anesthetist="nurse_anesthetist",
    clinical_psychologist="psychology",
    clinical_social_worker="social_worker",
    dental_anesthesiology="dental_anesthesia",
    diagnostic_radiology="radiology",
    epileptologists="epilepsy",
    general_practice="family_practice",
    geriatric_medicine="geriatrics",
    gynecological_oncology="gynecologic_oncology",
    hand_surgery="hand",
    hematopoietic_cell_transplantation_and_cellular_therapy="transplantation",
    hospice_palliative_care="palliative_medicine",
    hospitalist="hospital_medicine",
    interventional_pain_management="pain_management",
    marriage_and_family_therapist="family_counseling",
    maxillofacial_surgery="oral_and_maxillofacial_surgery",
    medical_genetics_and_genomics="medical_genetics",
    medical_toxicology="clinical_pharmacology_toxicology",
    mental_health_counselor="counseling",
    micrographic_dermatologic_surgery="dermatology",
    obstetrics_gynecology="obstetrics_and_gynecology",
    occupational_therapist_in_private_practice="occupational_therapy",
    oral_and_maxillofacial_pathology="oral_pathology",
    oral_and_maxillofacial_radiology="dental_radiology",
    oral_surgery="oral_and_maxillofacial_surgery",
    orofacial_pain="orofacial",
    orthodontics_and_dentofacial_orthopedics="orthodontics",
    osteopathic_manipulative_medicine="osteopath",
    otolaryngology="ear_nose_and_throat",
    pediatric_medicine="pediatrics",
    peripheral_vascular_disease="vascular",
    physical_medicine_and_rehabilitation="physical_medicine",
    physical_therapist_in_private_practice="physiotherapist",
    pulmonary_disease="pulmonology",
    qualified_audiologist="audiologist",
    qualified_speech_language_pathologist="speech_therapy",
    registered_dietitian_or_nutrition_professional="dietitian",
    undefined_non_physician_type="provider",
    undefined_physician_type="physician",
    undersea_and_hyperbaric_medicine="hyperbaric",
)
CREDENTIAL = dict(
    CREDENTIALS,
    do="physician",
    pa="physician_assistant",
    lpc="counseling",
    lmft="family_counseling",
    crna="nurse_anesthetist",
    aprn="nursing",
    fnp="nurse_practitioner",
    lpn="practical_nurse",
)
CREDENTIAL.pop("pharmd", None)


def discipline(label):
    key = (
        (label or "provider")
        .split(" (")[0]
        .lower()
        .replace("/", "_")
        .replace(" ", "_")
        .replace("-", "_")
    )
    return MAP.get(key, key)


def kind(code):
    if code in ("family_practice", "family_medicine", "general_practitioner"):
        return "family_doctor"
    if code in ("hospital", "clinic", "pharmacy"):
        return code
    if code in ("laboratory", "medical_lab", "laboratory_testing"):
        return "lab"
    if code in SPECIALISTS or code in (
        "hand",
        "neuropsychiatry",
        "epilepsy",
        "hyperbaric",
        "hematology_oncology",
        "vascular",
    ):
        return "specialist"
    return "other"
