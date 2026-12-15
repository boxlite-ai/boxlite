import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'

export function isBoxCommerciallyAdmitted(box: { creationAdmission?: BoxCreationAdmission }): boolean {
  // Rows and callers from before admission tracking have no field. Explicit
  // pending/rejected values must fail closed at every data-plane consumer.
  return box.creationAdmission === undefined || box.creationAdmission === BoxCreationAdmission.ADMITTED
}
