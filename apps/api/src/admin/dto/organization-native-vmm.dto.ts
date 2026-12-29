import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import { IsBoolean, IsDefined } from 'class-validator'

@ApiSchema({ name: 'AdminOrganizationNativeVmm' })
export class AdminOrganizationNativeVmmDto {
  @ApiProperty({ description: 'Use the Native VMM for new Boxes in this organization.' })
  @IsDefined()
  @IsBoolean()
  enabled: boolean
}
